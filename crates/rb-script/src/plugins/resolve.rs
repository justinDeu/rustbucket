//! Resolution (plugins 2.2): from the directories found, the enable entries
//! of every config layer and the grants the user approved, to the set of
//! plugins that load and the order they load in. Pure Rust: no Lua runs and
//! nothing touches the network. It reads the plugins' own files (manifest,
//! `hooks.json`, directory listings) and nothing else.

use super::components::{self, Components};
use super::manifest::{Manifest, valid_plugin_name};
use super::options;
use super::prompt_files::{ReplacementFile, combined_hash, replacement_files};
use super::source::{Candidate, tree_hash};
use rb_lua::PluginRoot;
use rb_schema::plugin::{
    GrantKind, GrantState, GrantStatus, HOOK_TIMEOUT_CEILING_MS, Phase, PluginDiagnostic,
    PluginInfo, PluginLimits, PluginOrigin, Severity,
};
use rb_schema::registry::Layer;
use semver::Version;
use serde_json::{Map, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};

/// A layer of config that names plugins, lowest first (plugins 3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConfigLayer {
    /// The user's `init.lua`: its spec and `rb.opt.claims`.
    User,
    /// A trusted workspace's `.rustbucket/init.lua` and `.rustbucket/init.local.lua`.
    Project,
    /// A layer the system that started the daemon wrote.
    Injected,
    /// `--plugin <name>=on|off` and `--plugin-opt`.
    Cli,
}

impl ConfigLayer {
    fn label(self) -> &'static str {
        match self {
            Self::User => "user config",
            Self::Project => "project config",
            Self::Injected => "injected layer",
            Self::Cli => "command line",
        }
    }

    fn registry_layer(self) -> Layer {
        match self {
            Self::User => Layer::User,
            Self::Project => Layer::Project,
            Self::Injected => Layer::Injected,
            Self::Cli => Layer::Session,
        }
    }

    /// Whether the layer may raise a plugin's `hook_timeout_max_ms`: a
    /// project's spec may not (plugins 3.1).
    fn may_raise_hook_timeout(self) -> bool {
        self != Self::Project
    }
}

/// What one layer says about one plugin.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EnableEntry {
    /// `None` configures without changing enablement.
    pub enabled: Option<bool>,
    pub hook_timeout_max_ms: Option<u64>,
    /// A spec names the plugin without saying `enabled` or `cond`: it is on
    /// unless a layer decides otherwise.
    pub named: bool,
    /// Plugins a spec entry's `dependencies` names: they load first when
    /// they are on. One that is off leaves the plugin loading, with a
    /// warning.
    pub depends: Vec<String>,
    /// Where the layer is written, for the reason of a plugin it turns off.
    pub source: Option<String>,
}

/// What one config layer says about plugins: the spec's entries and the
/// claims of `rb.opt.claims`.
#[derive(Clone, Debug)]
pub struct EnableLayer {
    pub layer: ConfigLayer,
    pub entries: BTreeMap<String, EnableEntry>,
    /// `"tool_replace:web_fetch": "my-fetch"`: the plugin the user names as
    /// the holder of a claim two plugins make (plugins 3.5).
    pub claims: BTreeMap<String, String>,
    /// What was wrong with the layer's text.
    pub problems: Vec<PluginDiagnostic>,
}

impl EnableLayer {
    pub fn empty(layer: ConfigLayer) -> Self {
        Self {
            layer,
            entries: BTreeMap::new(),
            claims: BTreeMap::new(),
            problems: Vec::new(),
        }
    }

    /// A layer of the claims `claims` names, `{ "<grant>:<id>": plugin }`.
    /// A claim that does not read is a diagnostic and costs that claim.
    pub fn claims(layer: ConfigLayer, claims: Option<&Value>, now: &str) -> Self {
        let mut out = Self::empty(layer);
        let mut problem = |plugin: Option<&str>, message: String| {
            out_problems(&mut out.problems, layer, plugin, message, now);
        };
        match claims {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (key, value) in map {
                    if !valid_claim_key(key) {
                        problem(
                            None,
                            format!(
                                "claims.{key}: not a claim. A claim is <grant>:<id> for \
                                 prompt_replace, agent_patch, tool_replace, tool_result_replace \
                                 or ui_replace, or compact_summary or spawn_backend"
                            ),
                        );
                        continue;
                    }
                    match value.as_str() {
                        Some(plugin) if valid_plugin_name(plugin) => {
                            out.claims.insert(key.clone(), plugin.to_string());
                        }
                        _ => problem(None, format!("claims.{key}: expected a plugin name")),
                    }
                }
            }
            Some(_) => problem(None, "claims: expected an object".to_string()),
        }
        out
    }
}

/// Whether `key` names a claim: `<grant>:<id>` for a grant that takes ids,
/// or the bare name of one of the two switches only one plugin may hold.
fn valid_claim_key(key: &str) -> bool {
    match key.split_once(':') {
        Some((grant, id)) => {
            !id.is_empty() && GrantKind::from_key(grant).is_some_and(|kind| kind.takes_ids())
        }
        None => matches!(
            GrantKind::from_key(key),
            Some(GrantKind::CompactSummary | GrantKind::SpawnBackend)
        ),
    }
}

fn out_problems(
    problems: &mut Vec<PluginDiagnostic>,
    layer: ConfigLayer,
    plugin: Option<&str>,
    message: String,
    now: &str,
) {
    problems.push(PluginDiagnostic::new(
        plugin,
        layer.registry_layer(),
        Severity::Warning,
        Phase::Resolve,
        format!("config ({}): {message}", layer.label()),
        now,
    ));
}

/// A grant the user decided, from `GrantStore` (plugins 3.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantApproval {
    pub plugin: String,
    /// The root of the plugin the user decided for (`PluginInfo.root`).
    /// `None` holds for any plugin of the name: a headless run's `--grant`.
    pub root: Option<String>,
    pub grant: GrantKind,
    pub id: Option<String>,
    /// `Approved` or `Refused`.
    pub state: GrantStatus,
    /// For `prompt_replace`: the SHA-256 of the replacement file the user
    /// saw. A changed file asks again.
    pub file_hash: Option<String>,
}

impl GrantApproval {
    /// The approval a headless run gives itself: `<plugin>:<grant>` for a
    /// switch, `<plugin>:<grant>:<id>` for one id of a grant that takes ids.
    pub fn for_run(spec: &str) -> Result<Self, String> {
        let bad = |why: &str| format!("--grant {spec}: {why}");
        let (plugin, grant) = spec
            .split_once(':')
            .ok_or_else(|| bad("expected <plugin>:<grant>[:<id>]"))?;
        if !valid_plugin_name(plugin) {
            return Err(bad("not a plugin name"));
        }
        Self::given(plugin, grant).map_err(|why| bad(&why))
    }

    /// The approval an entry of a spec's `grants` in the user's `init.lua`
    /// gives the plugin `plugin`: `<grant>` for a switch, `<grant>:<id>` for
    /// one id of a grant that takes ids. Like `--grant`, it is the user's
    /// own decision, holds for the plugin wherever it is, and records
    /// nothing.
    pub fn for_spec(plugin: &str, grant: &str) -> Result<Self, String> {
        Self::given(plugin, grant).map_err(|why| format!("grants entry {grant:?}: {why}"))
    }

    fn given(plugin: &str, grant: &str) -> Result<Self, String> {
        let (grant, id) = match grant.split_once(':') {
            Some((grant, id)) => (grant, Some(id)),
            None => (grant, None),
        };
        let grant = GrantKind::from_key(grant).ok_or_else(|| "no such grant".to_string())?;
        match (grant.takes_ids(), id) {
            (true, None) => return Err("this grant names ids: add :<id>".to_string()),
            (false, Some(_)) => return Err("this grant takes no id".to_string()),
            (_, Some("")) => return Err("empty id".to_string()),
            _ => {}
        }
        Ok(Self {
            plugin: plugin.to_string(),
            root: None,
            grant,
            id: id.map(str::to_string),
            state: GrantStatus::Approved,
            file_hash: None,
        })
    }
}

/// What resolution reads.
#[derive(Clone, Debug)]
pub struct ResolveInputs {
    pub candidates: Vec<Candidate>,
    /// Lowest first.
    pub layers: Vec<EnableLayer>,
    pub approvals: Vec<GrantApproval>,
    /// `rb.api_level`.
    pub api_level: u32,
    /// RFC 3339, the time diagnostics carry as their first sighting.
    pub now: String,
}

/// One plugin of the set.
#[derive(Clone, Debug)]
pub struct ResolvedPlugin {
    pub info: PluginInfo,
    /// `None` when `plugin.json` did not read.
    pub manifest: Option<Manifest>,
    pub root: PluginRoot,
    /// The directory on disk, when there is one.
    pub dir: Option<std::path::PathBuf>,
    pub components: Components,
    /// The options as the enable layers left them, sensitive keys included.
    /// `info.opts` is this without them. The plugin's own code reads these.
    pub options: Map<String, Value>,
    /// The sections an approved `prompt_replace` grant lets it replace or
    /// remove, each with the SHA-256 of every replacement file the approval
    /// covered (none for a section it may only remove). A replacement
    /// applies only with a file whose hash is listed.
    pub replace_files: BTreeMap<String, BTreeSet<String>>,
}

impl ResolvedPlugin {
    pub fn name(&self) -> &str {
        &self.info.name
    }

    /// Whether the plugin loads.
    pub fn loaded(&self) -> bool {
        self.info.enabled
    }
}

/// The plugin set: every plugin found, and the order the enabled ones load.
#[derive(Clone, Debug, Default)]
pub struct ResolvedSet {
    /// Every plugin found, enabled or not, by name.
    pub plugins: Vec<ResolvedPlugin>,
    /// Indexes into `plugins` of the enabled ones, in load order.
    pub order: Vec<usize>,
    /// What belongs to no plugin: a config entry naming a plugin that was
    /// not found, a layer that did not read.
    pub diagnostics: Vec<PluginDiagnostic>,
    /// The owner `rb.opt.claims` or `rb.opt.prompt.owner` names for a claim,
    /// and the file that named it: a claim the owner does not hold is an error in that file and is dropped.
    pub config_claims: BTreeMap<String, (String, String)>,
}

impl ResolvedSet {
    /// Drop the configuration claims whose owner does not hold them, and
    /// return one `(file, message)` per dropped claim. A claim that is not
    /// held is an error in the file that set it, not a reason to refuse the
    /// load.
    pub fn drop_unheld_config_claims(&mut self) -> Vec<(String, String)> {
        use rb_schema::plugin::{GrantKind, GrantStatus};
        let mut errors = Vec::new();
        let claims = std::mem::take(&mut self.config_claims);
        for (key, (owner, source)) in claims {
            let held = self.get(&owner).is_some_and(|plugin| {
                plugin.info.enabled
                    && plugin.info.grants.iter().any(|grant| {
                        matches!(grant.state, GrantStatus::Approved | GrantStatus::Implicit)
                            && (claim_key(grant.grant, grant.id.as_deref()).as_ref() == Some(&key)
                                || (grant.grant == GrantKind::ToolResultReplace
                                    && grant.id.as_deref() == Some("*")
                                    && key.starts_with("tool_result_replace:")))
                    })
            });
            if held {
                self.config_claims.insert(key, (owner, source));
            } else {
                errors.push((
                    source,
                    format!(
                        "configuration claim {key} names {owner}, which does not hold that \
                         claim. The claim is dropped"
                    ),
                ));
            }
        }
        errors
    }

    /// The enabled plugins in load order.
    pub fn loaded(&self) -> impl Iterator<Item = &ResolvedPlugin> {
        self.order.iter().map(|&index| &self.plugins[index])
    }

    pub fn get(&self, name: &str) -> Option<&ResolvedPlugin> {
        self.plugins.iter().find(|plugin| plugin.info.name == name)
    }

    /// `PluginInfo` of every plugin found: the enabled ones first, in the
    /// order they load, then the others by name. A client that builds from
    /// the list takes the load order from it (architecture 7.2).
    pub fn infos(&self) -> Vec<PluginInfo> {
        let loaded: BTreeSet<usize> = self.order.iter().copied().collect();
        self.order
            .iter()
            .copied()
            .chain((0..self.plugins.len()).filter(|index| !loaded.contains(index)))
            .map(|index| self.plugins[index].info.clone())
            .collect()
    }

    /// Every diagnostic of the set and of its plugins, errors first.
    pub fn all_diagnostics(&self) -> Vec<&PluginDiagnostic> {
        let mut all: Vec<&PluginDiagnostic> = self
            .diagnostics
            .iter()
            .chain(self.plugins.iter().flat_map(|p| &p.info.diagnostics))
            .collect();
        all.sort_by_key(|d| d.severity as u8);
        all
    }

    /// How many diagnostics are errors.
    pub fn error_count(&self) -> usize {
        self.all_diagnostics()
            .iter()
            .filter(|d| d.is_error())
            .count()
    }

    /// The roots `require` and `rb.rtp` search for this set, highest priority
    /// first. `config_roots` are the user's config directory and a trusted
    /// project's `.rustbucket/`, which rank above every plugin (plugins 2.1).
    pub fn module_roots(
        &self,
        config_roots: Vec<(PluginRoot, &str)>,
    ) -> Vec<rb_lua::runtime_path::ModuleRoot> {
        // A component of the runtime that is off keeps its modules on the
        // path, after everything that loads: every runtime module stays
        // requireable by its name.
        let loaded: BTreeSet<usize> = self.order.iter().copied().collect();
        let plugins: Vec<rb_lua::PluginModules> = self
            .loaded()
            .chain(
                self.plugins
                    .iter()
                    .enumerate()
                    .filter(|(index, plugin)| {
                        !loaded.contains(index) && plugin.info.origin.is_runtime()
                    })
                    .map(|(_, plugin)| plugin),
            )
            .map(|plugin| rb_lua::PluginModules {
                name: plugin.info.name.clone(),
                rank: match plugin.info.origin {
                    PluginOrigin::Runtime | PluginOrigin::Bundled => rb_lua::Rank::Bundled,
                    PluginOrigin::Installed { .. } => rb_lua::Rank::Installed,
                    PluginOrigin::User => rb_lua::Rank::User,
                    PluginOrigin::Project { .. } => rb_lua::Rank::Project,
                    PluginOrigin::Session => rb_lua::Rank::Session,
                },
                root: plugin.root.clone(),
            })
            .collect();
        rb_lua::plugins::module_roots(config_roots, &plugins)
    }

    /// The set with plugins `names` turned off, and every enabled plugin that
    /// depends on one of them, which is how a VM is rebuilt after
    /// `rb.plugin.disable` (plugins 3.3). A name that is not an enabled
    /// plugin changes nothing. Returns the names turned off, those asked for
    /// first, with the set.
    pub fn without(&self, names: &BTreeSet<String>) -> (ResolvedSet, Vec<String>) {
        let mut off: Vec<String> = Vec::new();
        for plugin in self.loaded() {
            if names.contains(plugin.name()) {
                off.push(plugin.name().to_string());
            }
        }
        let mut reasons: BTreeMap<String, String> = off
            .iter()
            .map(|name| (name.clone(), "turned off by rb.plugin.disable".to_string()))
            .collect();
        loop {
            let mut grew = false;
            for plugin in self.loaded() {
                if reasons.contains_key(plugin.name()) {
                    continue;
                }
                let cause = plugin
                    .info
                    .depends
                    .keys()
                    .find(|dependency| reasons.contains_key(*dependency));
                if let Some(cause) = cause {
                    reasons.insert(
                        plugin.name().to_string(),
                        format!("depends on {cause}, which is turned off"),
                    );
                    off.push(plugin.name().to_string());
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        let mut out = self.clone();
        for plugin in &mut out.plugins {
            if let Some(reason) = reasons.get(plugin.name()) {
                plugin.info.enabled = false;
                plugin.info.disabled_reason = Some(reason.clone());
            }
        }
        let plugins = &out.plugins;
        out.order.retain(|&index| plugins[index].info.enabled);
        (out, off)
    }

    /// Record a diagnostic found after resolution, on plugin `plugin` or on
    /// the set when it names none or one that is not in the set.
    pub fn push_diagnostic(&mut self, plugin: Option<&str>, diagnostic: PluginDiagnostic) {
        match plugin.and_then(|name| self.plugins.iter_mut().find(|p| p.name() == name)) {
            Some(plugin) => plugin.info.diagnostics.push(diagnostic),
            None => self.diagnostics.push(diagnostic),
        }
    }

    /// The skills of each enabled plugin that has some, in load order, for
    /// the session's `SkillRoots`. The runtime's and the bundled plugins'
    /// skills are marked shipped, so a skill of the user's of the same short
    /// name hides them.
    pub fn skill_dirs(&self) -> Vec<rb_tools::skills::PluginSkills> {
        self.loaded()
            .filter_map(|plugin| {
                plugin
                    .components
                    .skills
                    .clone()
                    .map(|source| rb_tools::skills::PluginSkills {
                        plugin: plugin.info.name.clone(),
                        source,
                        shipped: matches!(
                            plugin.info.origin,
                            PluginOrigin::Runtime | PluginOrigin::Bundled
                        ),
                    })
            })
            .collect()
    }

    /// The command hooks of the enabled plugins' `hooks.json`, in load
    /// order.
    ///
    /// Each carries the authority its plugin's grants give it: a hook of a
    /// plugin with no approved `tool_result_replace`, `turn_continue` or
    /// `compact_summary` grant loses those returns (plugins 6.4).
    pub fn command_hooks(&self) -> Vec<crate::hooks::CommandHookSpec> {
        self.loaded()
            .flat_map(|plugin| {
                let authority = crate::hooks::HookAuthority::from_grants(&plugin.info.grants);
                plugin
                    .components
                    .hooks
                    .iter()
                    .cloned()
                    .map(move |mut spec| {
                        spec.meta.authority = authority.clone();
                        spec
                    })
            })
            .collect()
    }

    /// The `mcp.json` of the enabled plugins, in load order.
    pub fn mcp_files(&self) -> Vec<components::McpFile> {
        self.loaded()
            .filter_map(|plugin| plugin.components.mcp.clone())
            .collect()
    }
}

fn origin_rank(origin: &PluginOrigin) -> u8 {
    match origin {
        PluginOrigin::Runtime | PluginOrigin::Bundled => 0,
        PluginOrigin::Installed { .. } => 1,
        PluginOrigin::User => 2,
        PluginOrigin::Project { .. } => 3,
        PluginOrigin::Session => 4,
    }
}

struct Entry {
    candidate: Candidate,
    name: String,
    manifest: Option<Manifest>,
    manifest_failed: bool,
    enabled: bool,
    reason: Option<String>,
    diagnostics: Vec<PluginDiagnostic>,
    shadowed: Vec<String>,
}

impl Entry {
    fn rank(&self) -> (u8, u32) {
        (
            origin_rank(&self.candidate.origin),
            self.candidate.root_index,
        )
    }

    fn version(&self) -> Version {
        self.manifest
            .as_ref()
            .map(|m| m.version.clone())
            .unwrap_or_else(|| Version::new(0, 0, 0))
    }

    fn diag(&mut self, severity: Severity, message: String, now: &str) {
        let mut d = PluginDiagnostic::new(
            Some(&self.name),
            self.candidate.origin.layer(),
            severity,
            Phase::Resolve,
            message,
            now,
        );
        d.file = Some("plugin.json".to_string());
        self.diagnostics.push(d);
    }

    /// Stop the plugin from loading, with the reason `/plugins` shows.
    fn disable(&mut self, severity: Severity, reason: String, now: &str) {
        self.enabled = false;
        self.diag(severity, reason.clone(), now);
        self.reason = Some(reason);
    }
}

/// Resolve the plugin set.
pub fn resolve(inputs: &ResolveInputs) -> ResolvedSet {
    let now = inputs.now.as_str();
    let mut set_diagnostics: Vec<PluginDiagnostic> = inputs
        .layers
        .iter()
        .flat_map(|layer| layer.problems.clone())
        .collect();

    // 1. Read every manifest.
    let mut entries: Vec<Entry> = inputs
        .candidates
        .iter()
        .map(|candidate| read_manifest(candidate, now))
        .collect();

    // 2. Shadowing by root priority. Two plugins of one name in the top root
    // of that name are an error naming both paths: neither loads.
    entries = shadow(entries, now);
    warn_runtime_replaced(&mut entries, &inputs.candidates, now);
    entries.sort_by(|a, b| {
        (&a.name, a.manifest_failed, a.rank(), &a.candidate.path).cmp(&(
            &b.name,
            b.manifest_failed,
            b.rank(),
            &b.candidate.path,
        ))
    });

    // A spec's `dependencies` order the load and never take a plugin down:
    // they are optional dependencies of any version.
    for entry in &mut entries {
        let Some(manifest) = entry.manifest.as_mut() else {
            continue;
        };
        for layer in &inputs.layers {
            for dep in layer
                .entries
                .get(&entry.name)
                .map(|named| named.depends.as_slice())
                .unwrap_or_default()
            {
                if *dep != entry.name && !manifest.depends.contains_key(dep) {
                    manifest
                        .optional_depends
                        .entry(dep.clone())
                        .or_insert(semver::VersionReq::STAR);
                }
            }
        }
    }

    // Config entries that name no plugin found.
    let names: BTreeSet<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    for layer in &inputs.layers {
        for name in layer.entries.keys() {
            if !names.contains(name.as_str()) {
                out_problems(
                    &mut set_diagnostics,
                    layer.layer,
                    Some(name),
                    format!("plugins.{name} names a plugin that was not found"),
                    now,
                );
            }
        }
    }

    // 3. Decide enabled: the highest layer that says so, else the plugin's
    // default.
    let mut limits: Vec<PluginLimits> = Vec::with_capacity(entries.len());
    for entry in &mut entries {
        limits.push(decide_enabled(entry, &inputs.layers, now));
    }

    // 4. API range, dependency ranges and conflicts. Disabling one plugin
    // can take its dependents with it, and a plugin that is off conflicts
    // with nothing, so dependencies settle first and a conflict costs one
    // plugin at a time: the dependencies settle again before the next one.
    check_api(&mut entries, inputs.api_level, now);
    loop {
        settle_depends(&mut entries, now);
        if !check_conflicts(&mut entries, now) {
            break;
        }
    }

    // 5. Load order. A cycle keeps its members, and what depends on them,
    // out of the set.
    let order = load_order(&mut entries, now);
    warn_off_spec_dependencies(&mut entries, &inputs.layers, now);

    // 6 and 7. Grants, then claims.
    // The replacement files are read once: the grant is decided on them and
    // the session applies exactly them.
    let replacements: Vec<BTreeMap<String, Vec<ReplacementFile>>> = entries
        .iter()
        .map(|entry| match &entry.manifest {
            Some(m) if !m.grants.ids(GrantKind::PromptReplace).is_empty() => {
                replacement_files(&entry.candidate.root)
            }
            _ => BTreeMap::new(),
        })
        .collect();
    let mut grants: Vec<Vec<GrantState>> = entries
        .iter()
        .zip(&replacements)
        .map(|(entry, files)| grant_states(entry, files, &inputs.approvals))
        .collect();
    check_claims(
        &mut entries,
        &mut grants,
        &inputs.layers,
        &mut set_diagnostics,
        now,
    );

    // Options, components and the info of each plugin.
    let mut plugins = Vec::with_capacity(entries.len());
    for (index, mut entry) in entries.into_iter().enumerate() {
        let limits = limits[index];
        let info_grants = grants[index].clone();
        let replace_files = approved_replacements(&info_grants, &replacements[index]);
        let (mut opts, mut options, components) = finish_plugin(&mut entry, limits, now);
        // A component's options are `rb.opt.<name>`: the loader puts in what
        // the files set, and with no files they are the defaults.
        if let Some(component) = rb_lua::config_runtime::component(&entry.name) {
            options = rb_lua::config_runtime::default_options(component);
            opts = options.clone();
        }
        let candidate = &entry.candidate;
        let manifest = entry.manifest.clone();
        let info = PluginInfo {
            name: entry.name.clone(),
            version: entry.version().to_string(),
            description: manifest
                .as_ref()
                .map(|m| m.description.clone())
                .unwrap_or_default(),
            origin: candidate.origin.clone(),
            root: candidate.path.clone(),
            // A project plugin's comes from the bytes trust hashed, never a
            // read of its own (`WorkspaceTrust::tree_hash`): the loader sets
            // it.
            tree_hash: match (&candidate.origin, &candidate.dir) {
                (PluginOrigin::Installed { .. } | PluginOrigin::Session, Some(dir)) => {
                    tree_hash(dir)
                }
                _ => None,
            },
            halves: components::halves(&candidate.root),
            enabled: entry.enabled,
            disabled_reason: entry.reason.clone(),
            depends: manifest
                .as_ref()
                .map(|m| {
                    m.depends
                        .iter()
                        .map(|(k, v)| (k.clone(), v.to_string()))
                        .collect()
                })
                .unwrap_or_default(),
            capabilities: manifest
                .as_ref()
                .map(|m| m.capabilities.clone())
                .unwrap_or_default(),
            grants: info_grants,
            sections: manifest
                .as_ref()
                .map(|m| m.prompt_sections.clone())
                .unwrap_or_default(),
            shadowed: entry.shadowed.clone(),
            overrides: Vec::new(),
            base_opts: Value::Object(opts.clone()),
            opts: Value::Object(opts),
            fn_opts: Vec::new(),
            limits,
            diagnostics: std::mem::take(&mut entry.diagnostics),
            keys: manifest
                .as_ref()
                .map(|m| m.keys.clone())
                .unwrap_or_default(),
            spec_keys: None,
            actions: manifest
                .as_ref()
                .map(|m| m.actions.clone())
                .unwrap_or_default(),
            panels: manifest
                .as_ref()
                .map(|m| m.panels.clone())
                .unwrap_or_default(),
        };
        plugins.push(ResolvedPlugin {
            info,
            manifest,
            root: entry.candidate.root.clone(),
            dir: entry.candidate.dir.clone(),
            components,
            options,
            replace_files,
        });
    }
    ResolvedSet {
        plugins,
        order,
        diagnostics: set_diagnostics,
        config_claims: Default::default(),
    }
}

fn read_manifest(candidate: &Candidate, now: &str) -> Entry {
    let mut entry = Entry {
        candidate: candidate.clone(),
        name: candidate.dir_name.clone(),
        manifest: None,
        manifest_failed: false,
        enabled: true,
        reason: None,
        diagnostics: Vec::new(),
        shadowed: Vec::new(),
    };
    let parsed = match candidate.root.read("plugin.json") {
        Some(text) => Manifest::parse(&text, &candidate.dir_name),
        None => Manifest::bare(&candidate.dir_name),
    };
    match parsed {
        Ok(manifest) => {
            entry.name = manifest.name.clone();
            entry.manifest = Some(manifest);
        }
        Err(errors) => {
            entry.manifest_failed = true;
            for error in &errors {
                entry.diag(Severity::Error, error.clone(), now);
            }
            entry.enabled = false;
            entry.reason = Some(format!(
                "plugin.json: {}{}",
                errors.first().map(String::as_str).unwrap_or("unreadable"),
                if errors.len() > 1 {
                    format!(" (and {} more)", errors.len() - 1)
                } else {
                    String::new()
                }
            ));
        }
    }
    entry
}

/// Keep the plugins of the highest root of each name. The lower copies become
/// `shadowed` roots on the ones that replaced them.
///
/// A plugin whose manifest did not read replaces nothing: it is listed, off,
/// with its errors, and the copy below it still loads. A broken override of a
/// bundled plugin must not take the bundled one down.
fn shadow(entries: Vec<Entry>, now: &str) -> Vec<Entry> {
    let mut by_name: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
    for entry in entries {
        by_name.entry(entry.name.clone()).or_default().push(entry);
    }
    let mut out = Vec::new();
    for (_, group) in by_name {
        let (broken, mut group): (Vec<Entry>, Vec<Entry>) =
            group.into_iter().partition(|entry| entry.manifest_failed);
        out.extend(broken);
        let Some(top) = group.iter().map(Entry::rank).max() else {
            continue;
        };
        let (mut winners, losers): (Vec<Entry>, Vec<Entry>) =
            group.drain(..).partition(|entry| entry.rank() == top);
        let lower: Vec<String> = {
            let mut sorted: Vec<&Entry> = losers.iter().collect();
            sorted.sort_by_key(|entry| std::cmp::Reverse(entry.rank()));
            sorted.iter().map(|e| e.candidate.path.clone()).collect()
        };
        if winners.len() > 1 {
            let paths: Vec<String> = winners.iter().map(|e| e.candidate.path.clone()).collect();
            let message = format!(
                "two plugins named {} in one root: {}. Neither loads",
                winners[0].name,
                paths.join(" and ")
            );
            for winner in &mut winners {
                winner.disable(Severity::Error, message.clone(), now);
            }
        }
        for winner in &mut winners {
            winner.shadowed = lower.clone();
        }
        out.extend(winners);
    }
    out
}

/// A project's or a session's plugin that takes a runtime component's place
/// changes what the harness does without the user's config saying so: say
/// which plugin replaced which component.
fn warn_runtime_replaced(entries: &mut [Entry], candidates: &[Candidate], now: &str) {
    for entry in entries.iter_mut() {
        let whose = match entry.candidate.origin {
            PluginOrigin::Project { .. } => "project's",
            PluginOrigin::Session => "session's",
            _ => continue,
        };
        if entry.manifest_failed || rb_lua::config_runtime::component(&entry.name).is_none() {
            continue;
        }
        let Some(runtime) = candidates
            .iter()
            .find(|c| c.origin.is_runtime() && c.dir_name == entry.name)
        else {
            continue;
        };
        // The runtime's own files, as `rustbucket plugin test runtime/<name>` runs
        // them from the source tree, replace nothing.
        if same_shipped_files(&runtime.root, &entry.candidate.root) {
            continue;
        }
        let message = format!(
            "the {whose} plugin '{name}' ({path}) replaces the runtime component '{name}'",
            name = entry.name,
            path = entry.candidate.path,
        );
        entry.diag(Severity::Warning, message, now);
    }
}

/// Whether `candidate` holds exactly the files `runtime` ships, with the same
/// bytes. What the binary embeds follows the bundle's rule: `.lua`, `.json`,
/// `.md` and `.txt` files, and nothing under `tests/`.
fn same_shipped_files(runtime: &PluginRoot, candidate: &PluginRoot) -> bool {
    fn walk(root: &PluginRoot, dir: &str, out: &mut BTreeMap<String, String>, depth: usize) {
        if depth > 16 {
            return;
        }
        for name in root.list(dir) {
            let rel = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            if root.is_file(&rel) {
                let shipped = [".lua", ".json", ".md", ".txt"]
                    .iter()
                    .any(|ext| name.ends_with(ext));
                if shipped && let Some(text) = root.read(&rel) {
                    out.insert(rel, text);
                }
            } else if !(dir.is_empty() && name == "tests") {
                walk(root, &rel, out, depth + 1);
            }
        }
    }
    let (mut a, mut b) = (BTreeMap::new(), BTreeMap::new());
    walk(runtime, "", &mut a, 0);
    walk(candidate, "", &mut b, 0);
    !a.is_empty() && a == b
}

fn decide_enabled(entry: &mut Entry, layers: &[EnableLayer], now: &str) -> PluginLimits {
    let mut limits = PluginLimits::default();
    let mut decided: Option<(bool, ConfigLayer, Option<String>)> = None;
    let mut spec_named = false;
    for layer in layers {
        let Some(named) = layer.entries.get(&entry.name) else {
            continue;
        };
        spec_named |= named.named;
        if let Some(flag) = named.enabled {
            // Layers come lowest first, so a later one overrides.
            decided = Some((flag, layer.layer, named.source.clone()));
        }
        if let Some(ms) = named.hook_timeout_max_ms {
            if !layer.layer.may_raise_hook_timeout() {
                let mut d = PluginDiagnostic::new(
                    Some(&entry.name),
                    layer.layer.registry_layer(),
                    Severity::Warning,
                    Phase::Resolve,
                    format!(
                        "{}: hook_timeout_max_ms ({}): only the user's spec, an injected layer or the command line may raise a hook's timeout. Ignored",
                        entry.name,
                        layer.layer.label()
                    ),
                    now,
                );
                d.file = Some("config".to_string());
                entry.diagnostics.push(d);
            } else if ms > HOOK_TIMEOUT_CEILING_MS {
                limits.hook_timeout_max_ms = HOOK_TIMEOUT_CEILING_MS;
                entry.diag(
                    Severity::Warning,
                    format!(
                        "hook_timeout_max_ms {ms} ({}) is above {HOOK_TIMEOUT_CEILING_MS}. Using {HOOK_TIMEOUT_CEILING_MS}",
                        layer.layer.label()
                    ),
                    now,
                );
            } else {
                limits.hook_timeout_max_ms = ms;
            }
        }
    }
    if entry.manifest_failed {
        return limits;
    }
    // The runtime always loads unless `rb.opt.<name>.enabled` says no, and
    // so does a plugin that replaces a component of it: it takes the place
    // of something always on, and the same option turns it off. A plugin the
    // person named on the command line loads too: the flag is the enabling.
    // A bundled plugin, like any other, loads when a spec names it.
    let replaces_runtime = rb_lua::config_runtime::component(&entry.name).is_some();
    let default = match entry.candidate.origin {
        PluginOrigin::Runtime => true,
        _ if replaces_runtime => true,
        _ => entry
            .manifest
            .as_ref()
            .and_then(|m| m.default_enabled)
            .unwrap_or(matches!(entry.candidate.origin, PluginOrigin::Session)),
    };
    match decided {
        None if spec_named => {}
        Some((true, ..)) => {}
        Some((false, _, Some(source))) => {
            entry.enabled = false;
            entry.reason = Some(format!("disabled by {source}"));
        }
        Some((false, layer, None)) => {
            entry.enabled = false;
            entry.reason = Some(format!("disabled in the {}", layer.label()));
        }
        None if default => {}
        None => {
            entry.enabled = false;
            entry.reason = Some(format!(
                "not enabled: name it in the spec, rb.plugins.setup({{ spec = {{ \"{}\" }} }})",
                entry.name
            ));
        }
    }
    limits
}

/// A spec dependency that is off: the plugin loads without it, and says so.
fn warn_off_spec_dependencies(entries: &mut [Entry], layers: &[EnableLayer], now: &str) {
    let off: BTreeMap<String, String> = entries
        .iter()
        .filter(|e| !e.enabled)
        .map(|e| {
            (
                e.name.clone(),
                e.reason.clone().unwrap_or_else(|| "off".to_string()),
            )
        })
        .collect();
    let names: BTreeSet<String> = entries.iter().map(|e| e.name.clone()).collect();
    for entry in entries.iter_mut().filter(|e| e.enabled) {
        let deps: BTreeSet<String> = layers
            .iter()
            .filter_map(|layer| layer.entries.get(&entry.name))
            .flat_map(|named| named.depends.iter().cloned())
            .collect();
        for dep in deps {
            let why = match off.get(&dep) {
                Some(reason) => reason.clone(),
                None if !names.contains(&dep) => "not installed".to_string(),
                None => continue,
            };
            entry.diag(
                Severity::Warning,
                format!(
                    "the spec's dependency {dep} is off ({why}); {} loads without it",
                    entry.name
                ),
                now,
            );
        }
    }
}

fn check_api(entries: &mut [Entry], level: u32, now: &str) {
    let at = Version::new(u64::from(level), 0, 0);
    for entry in entries.iter_mut().filter(|e| e.enabled) {
        let Some(manifest) = &entry.manifest else {
            continue;
        };
        if !manifest.api.matches(&at) {
            let reason = format!(
                "needs API level {}, this build is level {level}",
                manifest.api
            );
            entry.disable(Severity::Error, reason, now);
        }
    }
}

/// Disable the first enabled plugin that conflicts with another enabled one.
/// Returns whether it disabled one. A single plugin per call, because its
/// loss can lift the conflicts of the plugins after it.
fn check_conflicts(entries: &mut [Entry], now: &str) -> bool {
    for i in 0..entries.len() {
        if !entries[i].enabled {
            continue;
        }
        let Some(manifest) = entries[i].manifest.clone() else {
            continue;
        };
        let clash = manifest.conflicts.iter().find(|other| {
            entries
                .iter()
                .any(|e| e.enabled && e.name == **other && e.name != entries[i].name)
        });
        if let Some(other) = clash {
            let reason = format!("conflicts with the enabled plugin {other}");
            entries[i].disable(Severity::Error, reason, now);
            return true;
        }
    }
    false
}

/// Run [`check_depends`] until it disables nothing more: a plugin that goes
/// off takes the plugins that depend on it along.
fn settle_depends(entries: &mut [Entry], now: &str) {
    loop {
        let before = entries.iter().filter(|e| e.enabled).count();
        check_depends(entries, now);
        if entries.iter().filter(|e| e.enabled).count() == before {
            return;
        }
    }
}

fn check_depends(entries: &mut [Entry], now: &str) {
    // The first entry of a name is the one that can load: a broken copy of
    // the name sorts after it.
    let mut index: HashMap<String, usize> = HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        index.entry(entry.name.clone()).or_insert(i);
    }
    for i in 0..entries.len() {
        if !entries[i].enabled {
            continue;
        }
        let Some(manifest) = entries[i].manifest.clone() else {
            continue;
        };
        let mut failure: Option<String> = None;
        for (dep, req) in &manifest.depends {
            let found = index.get(dep).map(|&j| &entries[j]);
            match found {
                None => {
                    failure = Some(format!("depends on {dep}, which is not installed"));
                }
                Some(other) if !other.enabled => {
                    failure = Some(format!(
                        "depends on {dep}, which is not loaded: {}",
                        other.reason.as_deref().unwrap_or("disabled")
                    ));
                }
                Some(other) if !req.matches(&other.version()) => {
                    // Only one copy of a plugin exists, so two dependents
                    // with different ranges are reported, not solved: show
                    // every range asked of it.
                    let others: Vec<String> = entries
                        .iter()
                        .filter(|e| e.enabled && e.name != entries[i].name)
                        .filter_map(|e| {
                            e.manifest
                                .as_ref()
                                .and_then(|m| m.depends.get(dep))
                                .map(|r| format!("{} asks {r}", e.name))
                        })
                        .collect();
                    failure = Some(format!(
                        "needs {dep} {req}, but {dep} is version {}{}",
                        other.version(),
                        if others.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", others.join(", "))
                        }
                    ));
                }
                Some(_) => {}
            }
            if failure.is_some() {
                break;
            }
        }
        if failure.is_none() {
            // An optional dependency is checked when it is there.
            for (dep, req) in &manifest.optional_depends {
                if let Some(&j) = index.get(dep)
                    && entries[j].enabled
                    && !req.matches(&entries[j].version())
                {
                    failure = Some(format!(
                        "needs {dep} {req} when it is present, but {dep} is version {}",
                        entries[j].version()
                    ));
                    break;
                }
            }
        }
        if let Some(reason) = failure {
            // A component of the runtime that needs one the user turned off
            // goes off with it: that is the user's choice, not a fault.
            let quiet = entries[i].candidate.origin.is_runtime()
                && manifest.depends.keys().any(|dep| {
                    index.get(dep).is_some_and(|&j| {
                        entries[j].candidate.origin.is_runtime() && !entries[j].enabled
                    })
                });
            let severity = if quiet {
                Severity::Info
            } else {
                Severity::Error
            };
            entries[i].disable(severity, reason, now);
        }
    }
}

/// What breaks a tie between plugins that may load next: the root, the name,
/// then the entry's place.
type LoadKey = ((u8, u32), String, usize);

/// Topological order over `depends` and the optional dependencies that are
/// present. Ties go to the lower root, then the name. Returns indexes of
/// enabled entries.
fn load_order(entries: &mut [Entry], now: &str) -> Vec<usize> {
    let enabled: Vec<usize> = (0..entries.len()).filter(|&i| entries[i].enabled).collect();
    let index: HashMap<&str, usize> = enabled
        .iter()
        .map(|&i| (entries[i].name.as_str(), i))
        .collect();
    // before[i]: the plugins that must load before i.
    let mut before: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut after: HashMap<usize, Vec<usize>> = HashMap::new();
    for &i in &enabled {
        let Some(manifest) = &entries[i].manifest else {
            continue;
        };
        for dep in manifest
            .depends
            .keys()
            .chain(manifest.optional_depends.keys())
        {
            if let Some(&j) = index.get(dep.as_str()) {
                before.entry(i).or_default().push(j);
                after.entry(j).or_default().push(i);
            }
        }
    }
    let key = |i: usize| (entries[i].rank(), entries[i].name.clone(), i);
    let mut waiting: HashMap<usize, usize> = enabled
        .iter()
        .map(|&i| (i, before.get(&i).map_or(0, Vec::len)))
        .collect();
    let mut ready: BinaryHeap<Reverse<LoadKey>> = enabled
        .iter()
        .filter(|&&i| waiting[&i] == 0)
        .map(|&i| Reverse(key(i)))
        .collect();
    let mut order = Vec::new();
    while let Some(Reverse((_, _, i))) = ready.pop() {
        order.push(i);
        for &next in after.get(&i).into_iter().flatten() {
            let count = waiting.get_mut(&next).expect("an enabled plugin");
            *count -= 1;
            if *count == 0 {
                ready.push(Reverse(key(next)));
            }
        }
    }
    if order.len() < enabled.len() {
        let done: BTreeSet<usize> = order.iter().copied().collect();
        let left: Vec<usize> = enabled
            .iter()
            .copied()
            .filter(|i| !done.contains(i))
            .collect();
        let cycles = cycle_members(&left, &before);
        let members: BTreeSet<usize> = cycles.iter().flatten().copied().collect();
        for &i in &left {
            if members.contains(&i) {
                let cycle = cycles
                    .iter()
                    .find(|c| c.contains(&i))
                    .expect("a member is in a cycle");
                let mut names: Vec<&str> =
                    cycle.iter().map(|&m| entries[m].name.as_str()).collect();
                names.sort_unstable();
                let reason = format!("dependency cycle: {}", names.join(", "));
                entries[i].disable(Severity::Error, reason, now);
            } else {
                let culprit = before[&i]
                    .iter()
                    .find(|j| left.contains(j))
                    .map(|&j| entries[j].name.clone())
                    .unwrap_or_default();
                let reason =
                    format!("depends on {culprit}, which is in or behind a dependency cycle");
                entries[i].disable(Severity::Error, reason, now);
            }
        }
    }
    order
}

/// The strongly connected components of `nodes` that are cycles: more than
/// one member, or one that depends on itself.
fn cycle_members(nodes: &[usize], before: &HashMap<usize, Vec<usize>>) -> Vec<Vec<usize>> {
    struct Tarjan<'a> {
        before: &'a HashMap<usize, Vec<usize>>,
        nodes: &'a [usize],
        counter: usize,
        index: HashMap<usize, usize>,
        low: HashMap<usize, usize>,
        stack: Vec<usize>,
        on_stack: BTreeSet<usize>,
        out: Vec<Vec<usize>>,
    }
    impl Tarjan<'_> {
        fn visit(&mut self, v: usize) {
            self.index.insert(v, self.counter);
            self.low.insert(v, self.counter);
            self.counter += 1;
            self.stack.push(v);
            self.on_stack.insert(v);
            let next: Vec<usize> = self.before.get(&v).cloned().unwrap_or_default();
            for w in next {
                if !self.nodes.contains(&w) {
                    continue;
                }
                if !self.index.contains_key(&w) {
                    self.visit(w);
                    let low = self.low[&v].min(self.low[&w]);
                    self.low.insert(v, low);
                } else if self.on_stack.contains(&w) {
                    let low = self.low[&v].min(self.index[&w]);
                    self.low.insert(v, low);
                }
            }
            if self.low[&v] == self.index[&v] {
                let mut component = Vec::new();
                while let Some(w) = self.stack.pop() {
                    self.on_stack.remove(&w);
                    component.push(w);
                    if w == v {
                        break;
                    }
                }
                let self_loop = component.len() == 1
                    && self.before.get(&v).is_some_and(|deps| deps.contains(&v));
                if component.len() > 1 || self_loop {
                    self.out.push(component);
                }
            }
        }
    }
    let mut tarjan = Tarjan {
        before,
        nodes,
        counter: 0,
        index: HashMap::new(),
        low: HashMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        out: Vec::new(),
    };
    for &node in nodes {
        if !tarjan.index.contains_key(&node) {
            tarjan.visit(node);
        }
    }
    tarjan.out
}

/// The `prompt_replace` ids `grants` holds, with the hashes of the files
/// resolution decided them on.
fn approved_replacements(
    grants: &[GrantState],
    files: &BTreeMap<String, Vec<ReplacementFile>>,
) -> BTreeMap<String, BTreeSet<String>> {
    grants
        .iter()
        .filter(|g| {
            g.grant == GrantKind::PromptReplace
                && matches!(g.state, GrantStatus::Approved | GrantStatus::Implicit)
        })
        .filter_map(|g| g.id.clone())
        .map(|id| {
            let hashes = files
                .get(&id)
                .map(|files| files.iter().map(|f| f.sha256.clone()).collect())
                .unwrap_or_default();
            (id, hashes)
        })
        .collect()
}

fn grant_states(
    entry: &Entry,
    replacements: &BTreeMap<String, Vec<ReplacementFile>>,
    approvals: &[GrantApproval],
) -> Vec<GrantState> {
    let Some(manifest) = &entry.manifest else {
        return Vec::new();
    };
    let replacements: BTreeMap<&str, String> = replacements
        .iter()
        .map(|(id, files)| (id.as_str(), combined_hash(files)))
        .collect();
    let state_of = |kind: GrantKind, id: Option<&str>| -> GrantStatus {
        if matches!(
            entry.candidate.origin,
            PluginOrigin::Runtime | PluginOrigin::Bundled
        ) {
            return GrantStatus::Implicit;
        }
        let approval = approvals.iter().find(|a| {
            a.plugin == entry.name
                && a.root
                    .as_deref()
                    .is_none_or(|root| root == entry.candidate.path)
                && a.grant == kind
                && a.id.as_deref() == id
        });
        match approval {
            None => GrantStatus::Pending,
            Some(a) if a.state == GrantStatus::Refused => GrantStatus::Refused,
            Some(a) => {
                // A changed replacement file asks again. A headless run's
                // `--grant` (no root) approves the files as they are now.
                let file = (kind == GrantKind::PromptReplace && a.root.is_some())
                    .then(|| id.and_then(|id| replacements.get(id)))
                    .flatten();
                match file {
                    Some(hash) if a.file_hash.as_deref() != Some(hash.as_str()) => {
                        GrantStatus::Pending
                    }
                    _ => GrantStatus::Approved,
                }
            }
        }
    };
    let mut out = Vec::new();
    for kind in GrantKind::ALL {
        if kind.takes_ids() {
            for id in manifest.grants.ids(kind) {
                out.push(GrantState {
                    grant: kind,
                    id: Some(id.clone()),
                    state: state_of(kind, Some(id)),
                });
            }
        } else if manifest.grants.has_switch(kind) {
            out.push(GrantState {
                grant: kind,
                id: None,
                state: state_of(kind, None),
            });
        }
    }
    out
}

/// The claims two plugins may not both hold (plugins 3.5): ids that take
/// ids, from the manifests, and the switches only one plugin may have.
pub(super) fn claim_key(kind: GrantKind, id: Option<&str>) -> Option<String> {
    match (kind, id) {
        (
            GrantKind::PromptReplace
            | GrantKind::AgentPatch
            | GrantKind::ToolReplace
            | GrantKind::ToolResultReplace
            | GrantKind::UiReplace,
            Some(id),
        ) => Some(format!("{}:{id}", kind.key())),
        (GrantKind::CompactSummary | GrantKind::SpawnBackend, None) => Some(kind.key().to_string()),
        _ => None,
    }
}

/// Whether two claims on ids of one grant overlap. `*` of
/// `tool_result_replace` is every tool.
fn overlap(kind: GrantKind, a: Option<&str>, b: Option<&str>) -> Option<Option<String>> {
    if a == b {
        return Some(a.map(str::to_string));
    }
    if kind == GrantKind::ToolResultReplace {
        match (a, b) {
            (Some("*"), Some(other)) | (Some(other), Some("*")) => {
                return Some(Some(other.to_string()));
            }
            _ => {}
        }
    }
    None
}

fn check_claims(
    entries: &mut [Entry],
    grants: &mut [Vec<GrantState>],
    layers: &[EnableLayer],
    set_diagnostics: &mut Vec<PluginDiagnostic>,
    now: &str,
) {
    // Every claim an enabled plugin makes, in plugin order.
    struct Claim {
        entry: usize,
        grant: usize,
        kind: GrantKind,
        id: Option<String>,
    }
    let mut claims: Vec<Claim> = Vec::new();
    for (e, states) in grants.iter().enumerate() {
        if !entries[e].enabled {
            continue;
        }
        for (g, state) in states.iter().enumerate() {
            if claim_key(state.grant, state.id.as_deref()).is_some() {
                claims.push(Claim {
                    entry: e,
                    grant: g,
                    kind: state.grant,
                    id: state.id.clone(),
                });
            }
        }
    }
    // The conflicting claims, by the key the user would name.
    let mut conflicts: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    for (i, a) in claims.iter().enumerate() {
        for b in &claims[i + 1..] {
            if a.entry == b.entry || a.kind != b.kind {
                continue;
            }
            if let Some(on) = overlap(a.kind, a.id.as_deref(), b.id.as_deref()) {
                let key = claim_key(a.kind, on.as_deref()).expect("a claim has a key");
                let holders = conflicts.entry(key).or_default();
                for claim in [a, b] {
                    let held = (claim.entry, claim.grant);
                    if !holders.contains(&held) {
                        holders.push(held);
                    }
                }
            }
        }
    }
    // The user's word: the highest layer that names the key.
    let chosen = |key: &str| -> Option<(&str, ConfigLayer)> {
        layers
            .iter()
            .rev()
            .find_map(|layer| layer.claims.get(key).map(|p| (p.as_str(), layer.layer)))
    };
    for (key, holders) in conflicts {
        let names: Vec<String> = {
            let mut names: Vec<String> = holders
                .iter()
                .map(|&(e, _)| entries[e].name.clone())
                .collect();
            names.sort();
            names.dedup();
            names
        };
        let winner = chosen(&key).and_then(|(plugin, layer)| {
            if names.iter().any(|n| n == plugin) {
                Some(plugin.to_string())
            } else {
                out_problems(
                    set_diagnostics,
                    layer,
                    Some(plugin),
                    format!(
                        "claims.{key} names {plugin}, which does not hold that claim (held by {})",
                        names.join(" and ")
                    ),
                    now,
                );
                None
            }
        });
        for &(e, g) in &holders {
            if winner.as_deref() == Some(entries[e].name.as_str()) {
                continue;
            }
            grants[e][g].state = GrantStatus::Refused;
            let message = match &winner {
                Some(winner) => format!(
                    "claim {key} goes to {winner}, as the config says. {} does not get it",
                    entries[e].name
                ),
                None => format!(
                    "claim {key} is held by {}. Neither gets it. Name the winner in init.lua: rb.opt.claims = {{ [\"{key}\"] = \"{}\" }}",
                    names.join(" and "),
                    names[0]
                ),
            };
            let severity = if winner.is_some() {
                Severity::Info
            } else {
                Severity::Error
            };
            entries[e].diag(severity, message, now);
        }
    }
}

/// The options and components of a plugin that loads, and the diagnostics
/// they raised. A plugin that does not load has neither.
fn finish_plugin(
    entry: &mut Entry,
    limits: PluginLimits,
    now: &str,
) -> (Map<String, Value>, Map<String, Value>, Components) {
    let Some(manifest) = entry.manifest.clone().filter(|_| entry.enabled) else {
        return (Map::new(), Map::new(), Components::default());
    };
    // The manifest's defaults. The spec's `opts` go on top in the loader.
    let merged = options::merge(&manifest.config, &[]);
    let (components, diagnostics) = components::collect(
        &entry.name,
        &entry.candidate.root,
        entry.candidate.dir.as_ref(),
        limits,
        entry.candidate.origin.layer(),
        now,
    );
    entry.diagnostics.extend(diagnostics);
    (merged.public, merged.all, components)
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod tests;
