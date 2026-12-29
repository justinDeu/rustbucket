//! Loading a VM (overhaul decisions 2 and 5, as lazy.nvim's
//! `core/loader.lua` does it). Every VM runs the same steps:
//!
//! 1. Discover: the candidates, found with no Lua ([`Discovery`]).
//! 2. The user's `init.lua` and what it requires, then the values of the
//!    user's `settings.json` over it (`rb_lua::settings`), then, in a session's VM,
//!    the project's `.rustbucket/init.lua` when the user trusts the project, from the
//!    bytes the trust check hashed, then `.rustbucket/init.local.lua`. Every file
//!    runs top to bottom, once, in one environment. A namespace another VM
//!    owns is there and does nothing, and an effect raises: it belongs in a
//!    callback.
//! 3. Resolve: the spec folds into the enable layers and the set resolves
//!    (dependencies, conflicts, cycles, grants, claims). The options become
//!    final: the manifest defaults, then each spec fragment's `opts`. No plugin code has run.
//! 4. Every spec `init`.
//!    The bundled plugins' modules are on the path for these files, and a
//!    change they make to what a plugin registers is recorded
//!    (`intents.rs`).
//! 5. Per plugin, in dependency order: its data files (`agents/`,
//!    `commands/`, `tools/*.json`, `prompts/`) and `plugin/*.lua` in a
//!    session's VM, `service/*.lua` in the daemon's, then its spec `config`
//!    for this VM, which defaults to the plugin's own `rb.plugin.setup` with
//!    the final options. A script that fails costs only its plugin.
//!    Then the recorded changes apply.
//! 6. `after/plugin/*.lua` (`after/service/*.lua` in the daemon's VM) of
//!    every plugin, then the user's `after/init.lua`, then the project's.
//! 7. Freeze: the `rb.opt` patches apply, then the registries close.
//!
//! The daemon's VM never runs project files, and the session namespaces in
//! it are scratch: they take the calls, and what they hold is thrown away
//! when the load is over (`LuaHost::freeze_scratch`).

use super::LuaHost;
use crate::config::trust::TrustStore;
use crate::plugins::discover::{Discovery, discover_project};
use crate::plugins::{
    Candidate, ConfigLayer, EnableEntry, EnableLayer, GrantApproval, ProjectInit, ResolvedPlugin,
    ResolvedSet, WorkspaceTrust, project_code_globs,
};
use anyhow::Result;
use rb_lua::config::CollectedConfig;
use rb_lua::doc::VmKind;
use rb_lua::plugin_api::{KnownPlugin, PluginApi};
use rb_lua::plugin_spec::{PluginSpec, SpecApi, SpecLayer};
use rb_lua::{Owner, PluginRoot, Root};
use rb_schema::config::ConfigAuthority;
use rb_schema::plugin::{Phase, PluginDiagnostic, PluginOrigin, Severity};
use rb_schema::registry::Layer;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A file of the user's or the project's that failed: an `init.lua`, a module
/// it requires, a call it recorded for later. The file stopped where it
/// failed and everything else loaded, as in Neovim. The error is shown with
/// its file, line and traceback.
#[derive(Clone, Debug)]
pub struct ConfigError {
    /// The file, or the `file:line` that made a recorded call.
    pub path: String,
    /// The evaluation error, stringified.
    pub message: String,
}

/// What to load.
pub struct LoadPlan<'a> {
    /// The VM to build: a session's or the daemon's.
    pub kind: VmKind,
    /// The candidates, found with no Lua.
    pub discovery: &'a Discovery,
    /// The user's global `init.lua`, whether or not it exists.
    pub user_init: Option<&'a Path>,
    /// The session's project: where it is and how the user decided. The
    /// daemon's VM has none.
    pub project: Option<ProjectPlan<'a>>,
    pub exec: rb_tools::exec::Exec,
    /// The session's skill directories before any script adds to them: the
    /// user's, whether the project's apply, and the plugins' (which the
    /// loader replaces with those of the set it loads).
    pub skills: rb_tools::skills::SkillRoots,
    /// The session's working directory, which the project's skills are found
    /// from.
    pub cwd: Option<&'a Path>,
    /// Where the bindings find the data, the config and the home directory,
    /// and which session the VM serves.
    pub context: super::api::HostContext,
}

/// A session's project.
#[derive(Clone, Copy)]
pub enum ProjectPlan<'a> {
    /// Check the project of `cwd` against `trust` once the user's files have
    /// said which plugins are on, then run what trust allows.
    Assess {
        cwd: &'a Path,
        trust: &'a TrustStore,
        /// A headless run told to trust the workspace (`rustbucket run --trust`).
        run_trust: bool,
    },
    /// A project file the caller trusted itself: it runs, and its `.rustbucket/` is
    /// the project layer.
    Trusted(TrustedInit<'a>),
}

/// A trusted project's config file. `source` is the text the trust check
/// hashed, so the code that runs is the code the user trusted.
#[derive(Clone, Copy)]
pub struct TrustedInit<'a> {
    pub path: &'a Path,
    pub source: &'a str,
    pub approved: &'a rb_lua::runtime_path::ApprovedSources,
}

/// A loaded VM.
pub struct Loaded {
    pub host: LuaHost,
    /// The set the VM was built from, with every problem the load found.
    pub set: ResolvedSet,
    /// Config files that evaluated cleanly, in load order.
    pub loaded_paths: Vec<String>,
    /// Config files that failed to evaluate.
    pub init_errors: Vec<ConfigError>,
    /// The skill directories the plugins' and the user's scripts registered
    /// with `rb.skills.register_root`.
    pub skill_roots: Vec<rb_tools::skills::RegisteredRoot>,
    /// What the scripts, the plugins' `prompts/` files and the config files
    /// did to the system prompt.
    pub prompt: rb_agent::prompt::PromptPlan,
    /// Where the project stands with the user. Unassessed without a project.
    pub trust: WorkspaceTrust,
    /// The globs the plugins the user's files enable treat as project code:
    /// what the trust check hashed besides the project's own files.
    pub project_code: Vec<String>,
    /// The values of the user's `settings.json` that hide a different one
    /// the user's `init.lua` set.
    pub settings_hidden: Vec<rb_lua::settings::Hidden>,
}

/// A diagnostic and the plugin it belongs to, `None` for the set.
pub(super) type Problem = (Option<String>, PluginDiagnostic);

/// Build the VM.
pub fn load(plan: &LoadPlan<'_>) -> Result<Loaded> {
    load_bootstrap(plan, false)
}

/// A dormant load (a handoff candidate, or a rollback of the old binary)
/// closes the bootstrap: an effect a script runs at load is refused, not
/// applied, and counted (`LuaHost::bootstrap_refusals`). It fails exactly
/// when an ordinary load fails. What an ordinary start tolerates (a config
/// file that stops halfway, a plugin with an error) a dormant start
/// tolerates too. The host reports these and runs the scripts again once the
/// generation commits.
pub fn load_bootstrap(plan: &LoadPlan<'_>, dormant: bool) -> Result<Loaded> {
    load_gated(plan, &|host| {
        if dormant {
            host.hooks.actor.close_bootstrap();
        }
    })
}

pub fn load_bound(plan: &LoadPlan<'_>, lifecycle: &crate::admission::Lifecycle) -> Result<Loaded> {
    load_gated(plan, &|host| host.bind_lifecycle(lifecycle))
}

fn load_gated(plan: &LoadPlan<'_>, bind: &dyn Fn(&LuaHost)) -> Result<Loaded> {
    pass(plan, bind)
}

fn layer_of(spec: SpecLayer) -> Layer {
    match spec {
        SpecLayer::User => Layer::User,
        SpecLayer::Project | SpecLayer::ProjectLocal => Layer::Project,
    }
}

fn owner_of(spec: SpecLayer) -> Owner {
    match spec {
        SpecLayer::User => Owner::User,
        SpecLayer::Project | SpecLayer::ProjectLocal => Owner::Project,
    }
}

pub(super) fn config_layer(owner: &Owner) -> Layer {
    match owner {
        Owner::Project => Layer::Project,
        _ => Layer::User,
    }
}

pub(super) fn diagnostic(
    plugin: Option<&str>,
    layer: Layer,
    severity: Severity,
    phase: Phase,
    file: Option<&str>,
    message: String,
) -> PluginDiagnostic {
    let mut d = PluginDiagnostic::new(
        plugin,
        layer,
        severity,
        phase,
        message,
        &rb_schema::time::rfc3339_now(),
    );
    d.file = file.map(str::to_string);
    d
}

fn known_plugins(set: &ResolvedSet) -> Vec<KnownPlugin> {
    set.loaded()
        .map(|plugin| KnownPlugin {
            name: plugin.name().to_string(),
            info: serde_json::to_value(&plugin.info).unwrap_or_default(),
            root: plugin.root.clone(),
            opts: plugin.options.clone(),
        })
        .collect()
}

/// `set` with only its runtime components loaded: their modules are on the
/// path before any init file runs, as `$VIMRUNTIME/lua` is.
fn runtime_of(set: &ResolvedSet) -> ResolvedSet {
    let mut runtime = set.clone();
    let plugins = &runtime.plugins;
    runtime
        .order
        .retain(|&index| plugins[index].info.origin.is_runtime());
    runtime
}

/// The enable layer of the runtime: each component whose
/// `rb.opt.<name>.enabled` is false, off. It goes above the spec's layers;
/// no spec names a component.
fn runtime_toggles(effective: &BTreeMap<String, serde_json::Value>) -> EnableLayer {
    let mut layer = EnableLayer::empty(ConfigLayer::User);
    for component in rb_lua::config_runtime::COMPONENTS {
        let (on, _) = rb_lua::config_runtime::options_of(component, effective);
        if !on {
            layer.entries.insert(
                component.name.to_string(),
                EnableEntry {
                    enabled: Some(false),
                    named: true,
                    source: Some(format!("rb.opt.{}.enabled", component.path)),
                    ..EnableEntry::default()
                },
            );
        }
    }
    layer
}

/// The options of every plugin of `set` that a runtime component's name
/// names: what `rb.opt.<name>` holds, past the files that set it. A plugin
/// that replaces a component (a user's or a session's plugin of the name)
/// takes the component's options.
fn runtime_options(set: &mut ResolvedSet, effective: &BTreeMap<String, serde_json::Value>) {
    for plugin in &mut set.plugins {
        let Some(component) = rb_lua::config_runtime::component(plugin.name()) else {
            continue;
        };
        let (_, opts) = rb_lua::config_runtime::options_of(component, effective);
        plugin.info.opts = serde_json::Value::Object(opts.clone());
        plugin.info.base_opts = plugin.info.opts.clone();
        plugin.options = opts;
    }
}

/// A plugin owns its top-level module, as in Neovim: `git.*` is the git
/// plugin's, `rb.*` the runtime's. A plugin that provides a module the
/// runtime has shadows it for every caller: a warning, with both files. A
/// plugin that replaces the component the module belongs to is the
/// component, and the user's own files override on purpose: neither warns.
fn warn_runtime_shadows(set: &mut ResolvedSet, runtime: &ResolvedSet) {
    let mut found: Vec<(String, PluginDiagnostic)> = Vec::new();
    for plugin in set.loaded() {
        if plugin.info.origin.is_runtime() {
            continue;
        }
        for module in rb_lua::plugins::modules_under(&plugin.root, "rb") {
            for component in runtime.plugins.iter() {
                if component.name() == plugin.name() {
                    continue;
                }
                let root = rb_lua::ModuleRoot::for_plugin(
                    component.root.clone(),
                    "runtime",
                    component.name(),
                );
                let Some(theirs) = rb_lua::runtime_path::module_file(&root, &module) else {
                    continue;
                };
                let mine = rb_lua::runtime_path::module_file(&module_root_of(plugin), &module)
                    .unwrap_or_default();
                found.push((
                    plugin.name().to_string(),
                    diagnostic(
                        Some(plugin.name()),
                        plugin.info.origin.layer(),
                        Severity::Warning,
                        Phase::Load,
                        None,
                        format!(
                            "module {module:?} of plugin {name} ({mine}) shadows the runtime's \
                             ({theirs}, of {component}). A plugin owns its own top-level \
                             module, such as {name}.*; rb.* is the runtime's and your config's",
                            name = plugin.name(),
                            component = component.name(),
                        ),
                    ),
                ));
            }
        }
    }
    for (plugin, diagnostic) in found {
        set.push_diagnostic(Some(&plugin), diagnostic);
    }
}

/// The names of the plugins of `candidates` found outside the runtime: a
/// spec may name one that replaces a runtime component.
///
/// A plugin whose manifest does not read replaces nothing: the runtime's
/// copy wins, so the spec may not name it.
fn found_names(candidates: &[Candidate]) -> Vec<String> {
    candidates
        .iter()
        .filter(|candidate| !candidate.origin.is_runtime())
        .filter_map(|candidate| {
            let manifest = match candidate.root.read("plugin.json") {
                Some(text) => crate::plugins::Manifest::parse(&text, &candidate.dir_name),
                None => crate::plugins::Manifest::bare(&candidate.dir_name),
            };
            manifest.ok().map(|manifest| manifest.name)
        })
        .collect()
}

/// The spec entries left out because they name a runtime component, as
/// errors of the files that wrote them.
/// The approvals the `grants` of the user's spec give. Each is bound to
/// the directory of the plugin of that name in `user_set`, the set the
/// user's files resolve to, and only when that plugin is the user's own
/// (`<config>/plugins/`) or from the plugin store: a project's or a
/// session's plugin of the same name gets nothing. Bound to a directory, a
/// `prompt_replace` grant still asks about each replacement file, as a card
/// approval does. An entry that names no grant, or no such plugin, is an
/// error of the file it is in, and the rest load.
fn spec_grants(
    specs: &[PluginSpec],
    user_set: &ResolvedSet,
    errors: &mut Vec<ConfigError>,
) -> Vec<GrantApproval> {
    let mut approvals = Vec::new();
    for spec in specs {
        let Some(grants) = &spec.grants else {
            continue;
        };
        let mut error = |why: String| {
            errors.push(ConfigError {
                path: spec.sources.last().cloned().unwrap_or_default(),
                message: format!("rb.plugins.setup: {}: {why}", spec.name),
            })
        };
        let root = match user_set.get(&spec.name) {
            Some(plugin)
                if matches!(
                    plugin.info.origin,
                    PluginOrigin::User | PluginOrigin::Installed { .. }
                ) =>
            {
                plugin.info.root.clone()
            }
            Some(plugin) => {
                error(format!(
                    "grants go to a plugin of your config dir or the plugin store, and {} is a \
                     {} plugin",
                    spec.name,
                    match plugin.info.origin {
                        PluginOrigin::Runtime | PluginOrigin::Bundled =>
                            "shipped (its grants are implicit)",
                        PluginOrigin::Session => "session",
                        _ => "project",
                    }
                ));
                continue;
            }
            None => {
                error(format!("no plugin named {} to give grants to", spec.name));
                continue;
            }
        };
        for grant in grants {
            match GrantApproval::for_spec(&spec.name, grant) {
                Ok(approval) => approvals.push(GrantApproval {
                    root: Some(root.clone()),
                    ..approval
                }),
                Err(why) => error(why),
            }
        }
    }
    approvals
}

/// What the load tells the user about a project a `rb.trust` line trusts:
/// a warning at every load until the user acknowledges the files as they are
/// (`/trust`, `rustbucket trust`), and again after they change. A record that is
/// missing or does not read counts as not acknowledged. The hash of the files
/// that load is noted each time.
fn config_trust_notice(
    trust: &WorkspaceTrust,
    trusts: &super::api::trust::ConfigTrusts,
    store: &TrustStore,
    now: &str,
) -> Option<PluginDiagnostic> {
    let hash = trust.loaded_hash()?;
    let source = trusts
        .find(trust.root())
        .map(|trust| trust.source)
        .unwrap_or_else(|| "init.lua".to_string());
    let (acknowledged, _) = store.config_record(trust.root());
    if let Err(error) = store.note_config_trust(trust.root(), hash, false, now) {
        tracing::warn!(target: "rustbucket::plugin", %error, "could not note the hash of a trusted project");
    }
    let why = match acknowledged {
        Some(acknowledged) if acknowledged == hash => return None,
        Some(_) => "changed since you acknowledged it",
        None => "has not been acknowledged",
    };
    let message = format!(
        "the project code of {} {why} ({}). It loaded as it is because {source} trusts the \
         project (rb.trust). Read it, then run /trust (or `rustbucket trust {}`) to acknowledge it; this \
         warning repeats until you do",
        trust.root().display(),
        trust.items().join(", "),
        trust.root().display(),
    );
    let mut diagnostic = PluginDiagnostic::new(
        None,
        Layer::User,
        Severity::Warning,
        Phase::Resolve,
        message,
        now,
    );
    diagnostic.file = Some(source);
    Some(diagnostic)
}

fn spec_problems(spec: &SpecApi, errors: &mut Vec<ConfigError>) {
    for problem in spec.take_problems() {
        errors.push(ConfigError {
            path: problem.source,
            message: format!("rb.plugins.setup: {}", problem.message),
        });
    }
}

/// The `.lua` files of `dir` in a plugin, in byte order of their names.
fn scripts(root: &PluginRoot, dir: &str) -> Vec<String> {
    root.list(dir)
        .into_iter()
        .filter(|name| name.ends_with(".lua"))
        .map(|name| format!("{dir}/{name}"))
        .filter(|rel| root.is_file(rel))
        .collect()
}

/// Run the scripts of `dir` of `plugin`, in name order. A script that errors
/// stops the plugin, which is then in `failed`: its later scripts, its
/// `config` and its `after/` files do not run, and the rest of the set
/// loads.
fn run_scripts(
    host: &LuaHost,
    plugin: &ResolvedPlugin,
    dir: &str,
    failed: &mut BTreeSet<String>,
    problems: &mut Vec<Problem>,
) {
    if failed.contains(plugin.name()) {
        return;
    }
    for rel in scripts(&plugin.root, dir) {
        let Some(source) = plugin.root.read(&rel) else {
            continue;
        };
        host.set_hook_owner(&format!("plugin:{}", plugin.name()));
        if let Err(error) = host.run_plugin_entry(plugin.name(), &rel, &source) {
            fail(
                plugin,
                Some(&rel),
                Phase::Load,
                error.to_string(),
                failed,
                problems,
            );
            return;
        }
    }
}

fn fail(
    plugin: &ResolvedPlugin,
    file: Option<&str>,
    phase: Phase,
    message: String,
    failed: &mut BTreeSet<String>,
    problems: &mut Vec<Problem>,
) {
    failed.insert(plugin.name().to_string());
    problems.push((
        Some(plugin.name().to_string()),
        diagnostic(
            Some(plugin.name()),
            plugin.info.origin.layer(),
            Severity::Error,
            phase,
            file,
            message,
        ),
    ));
}

/// Make every plugin's environment (`entries.rs`) before any script runs. A
/// plugin whose environment cannot be made is in `failed`: none of its
/// scripts run. `made` holds the root each name's environment was made for.
/// The bundled plugins' come before `init.lua`, and a plugin that shadows
/// one (a spec `dir`, a project's `.rustbucket/plugins/<name>`) gets one of its own:
/// it never runs with the bundled one's hidden namespaces, chunk names or
/// modules.
fn make_envs(
    host: &LuaHost,
    set: &ResolvedSet,
    made: &mut BTreeMap<String, String>,
    failed: &mut BTreeSet<String>,
    problems: &mut Vec<Problem>,
) {
    for plugin in set.loaded() {
        let root = module_root_of(plugin).path();
        match made.get(plugin.name()) {
            Some(before) if *before == root => continue,
            Some(before) => warn_shadowed(host, plugin, before, problems),
            None => {}
        }
        made.insert(plugin.name().to_string(), root);
        if let Err(error) = host.make_plugin_env(plugin) {
            failed.insert(plugin.name().to_string());
            problems.push((
                Some(plugin.name().to_string()),
                diagnostic(
                    Some(plugin.name()),
                    plugin.info.origin.layer(),
                    Severity::Error,
                    Phase::Load,
                    None,
                    error.to_string(),
                ),
            ));
        }
    }
}

/// The module root of `plugin`; its `path()` is the plugin's directory, or
/// `bundled:<name>`.
fn module_root_of(plugin: &ResolvedPlugin) -> rb_lua::ModuleRoot {
    rb_lua::ModuleRoot::for_plugin(plugin.root.clone(), "", plugin.name())
}

/// A module `init.lua` required from the plugin that `plugin` shadows stays
/// what it was for the files that hold it: say so, with both files. The
/// plugin's own `require` gets its own module, from its fresh environment.
fn warn_shadowed(
    host: &LuaHost,
    plugin: &ResolvedPlugin,
    before: &str,
    problems: &mut Vec<Problem>,
) {
    let owner = Owner::Plugin(plugin.name().to_string());
    let modules = rb_lua::env::modules_of(host.lua(), &owner).unwrap_or_default();
    let root = module_root_of(plugin);
    for (module, file) in modules {
        let now = rb_lua::runtime_path::module_file(&root, &module)
            .unwrap_or_else(|| format!("nothing (no such module under {})", root.path()));
        problems.push((
            Some(plugin.name().to_string()),
            diagnostic(
                Some(plugin.name()),
                plugin.info.origin.layer(),
                Severity::Warning,
                Phase::Load,
                None,
                format!(
                    "module {module:?} was required from {file}, of the {name} at {before}; \
                     {name} now loads from {}, so its own require of {module:?} gets {now}, \
                     and the files that required it before keep the old module",
                    root.path(),
                    name = plugin.name(),
                ),
            ),
        ));
    }
}

/// Register what each plugin declares without Lua: its `agents/*.md` and its
/// `commands/*.md`. They are in the session's registries before any script
/// runs, so a script can patch an agent or disable a command it ships. A
/// file that does not load is an error diagnostic, and the plugin goes on.
fn load_declared(host: &LuaHost, plugin: &ResolvedPlugin, problems: &mut Vec<Problem>) {
    use crate::commands::{Action, Registered, full_name};
    use rb_agent::agents::{MarkdownOptions, parse_agent_markdown};
    let stem = |rel: &str| {
        Path::new(rel)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    };
    {
        let layer = plugin.info.origin.layer();
        let owner = format!("plugin:{}", plugin.name());
        let mut report = |severity, rel: &str, message: String| {
            problems.push((
                Some(plugin.name().to_string()),
                diagnostic(
                    Some(plugin.name()),
                    layer,
                    severity,
                    Phase::Load,
                    Some(rel),
                    message,
                ),
            ));
        };
        for rel in &plugin.components.agents {
            let Some(text) = plugin.root.read(rel) else {
                report(Severity::Error, rel, "the file cannot be read".to_string());
                continue;
            };
            let options = MarkdownOptions {
                name: Some(stem(rel)),
                prefix: Some(plugin.name().to_string()),
                ..MarkdownOptions::default()
            };
            match parse_agent_markdown(&text, &options) {
                Ok(loaded) => {
                    for key in &loaded.ignored {
                        report(
                            Severity::Warning,
                            rel,
                            format!("the front matter key `{key}` is not read"),
                        );
                    }
                    if let Err(e) = host.agents().register_loaded(loaded.agent, &owner) {
                        report(Severity::Error, rel, e);
                    }
                }
                Err(e) => report(Severity::Error, rel, e.to_string()),
            }
        }
        for rel in &plugin.components.commands {
            let Some(text) = plugin.root.read(rel) else {
                report(Severity::Error, rel, "the file cannot be read".to_string());
                continue;
            };
            let local = stem(rel);
            if !crate::plugins::valid_name_part(&local) {
                report(
                    Severity::Error,
                    rel,
                    format!("the command name {local:?} is not [a-z0-9_.-]{{1,64}}"),
                );
                continue;
            }
            match crate::commands::markdown::parse_prompt_command(&text) {
                Ok(parsed) => {
                    for warning in parsed.warnings {
                        report(Severity::Warning, rel, warning);
                    }
                    let entry = Registered {
                        name: full_name(Some(plugin.name()), &local),
                        plugin: Some(plugin.name().to_string()),
                        local,
                        owner: owner.clone(),
                        spec: parsed.spec,
                        action: Action::Prompt { body: parsed.body },
                    };
                    if let Err(e) = host.commands().register_prompt(entry) {
                        report(Severity::Error, rel, e);
                    }
                }
                Err(e) => report(Severity::Error, rel, e),
            }
        }
    }
}

/// Register the tools the plugins declare as data (`tools/*.json`). A file
/// that does not read, or a tool the registry refuses, is a diagnostic: the
/// plugin and its other tools load.
fn register_data_tools(host: &LuaHost, plugin: &ResolvedPlugin, problems: &mut Vec<Problem>) {
    {
        for rel in &plugin.components.tools {
            let Some(text) = plugin.root.read(rel) else {
                continue;
            };
            let result = crate::plugins::tools_json::read(&text)
                .and_then(|spec| host.register_data_tool(plugin.name(), rel, spec));
            if let Err(message) = result {
                problems.push((
                    Some(plugin.name().to_string()),
                    diagnostic(
                        Some(plugin.name()),
                        plugin.info.origin.layer(),
                        Severity::Error,
                        Phase::Load,
                        Some(rel),
                        message,
                    ),
                ));
            }
        }
    }
}

/// Register what the plugins' `prompts/*.md` files declare. A file that
/// does not register is a diagnostic, and the plugin goes on.
fn register_prompt_files(host: &LuaHost, plugin: &ResolvedPlugin, problems: &mut Vec<Problem>) {
    if !plugin.components.prompts.is_empty() {
        for (rel, message) in host
            .prompt_registry()
            .register_files(plugin.name(), &plugin.components.prompts)
        {
            // A replacement that waits for its grant is not a fault of the
            // plugin's.
            let severity = if message.starts_with("replacement of") {
                Severity::Warning
            } else {
                Severity::Error
            };
            problems.push((
                Some(plugin.name().to_string()),
                diagnostic(
                    Some(plugin.name()),
                    plugin.info.origin.layer(),
                    severity,
                    Phase::Load,
                    Some(&rel),
                    message,
                ),
            ));
        }
    }
}

impl LuaHost {
    /// Tell the prompt registry what each plugin of `set` declared and
    /// holds: its sections, their cap, its files and the sections it may
    /// replace.
    pub fn set_prompt_facts(&self, set: &ResolvedSet) {
        self.prompt_registry().set_plugins(
            set.loaded()
                .enumerate()
                .map(|(rank, plugin)| {
                    let manifest = plugin.manifest.as_ref();
                    (
                        plugin.name().to_string(),
                        super::api::prompt::PluginPrompt {
                            sections: plugin.info.sections.clone(),
                            max_section_bytes: manifest
                                .map_or(rb_agent::prompt::sections::DEFAULT_SECTION_BYTES, |m| {
                                    m.max_section_bytes
                                }),
                            root: plugin.root.clone(),
                            rank,
                            replace: plugin.replace_files.clone(),
                            runtime: plugin.info.origin.is_runtime(),
                        },
                    )
                })
                .collect(),
        );
    }

    /// Step 8 for the prompt: nothing registers after this. The files'
    /// `rb.opt.prompt` applies on top.
    pub fn freeze_prompt(&self, problems: &mut Vec<Problem>) -> rb_agent::prompt::PromptPlan {
        let (plan, notes) = self.prompt_registry().freeze(self.agent_patches());
        // Only a session assembles a prompt: in another VM `rb.prompt` takes
        // the component's calls and drops them, and nothing falls back.
        let session = self.kind() == rb_lua::doc::VmKind::Session;
        for note in notes.into_iter().filter(|note| session || !note.error) {
            let (plugin, severity) = if note.error {
                (Some(super::api::prompt::PROMPT_COMPONENT), Severity::Error)
            } else {
                (None, Severity::Warning)
            };
            problems.push((
                plugin.map(str::to_string),
                diagnostic(
                    plugin,
                    Layer::User,
                    severity,
                    Phase::Freeze,
                    None,
                    note.message,
                ),
            ));
        }
        plan
    }

    /// Give the hook and tool registries each plugin's resolved grants
    /// before its scripts and setup callbacks register handlers.
    fn set_plugin_facts(&self, set: &ResolvedSet) {
        self.hooks
            .table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_plugin_grants(set);
        self.tool_registry().set_plugin_facts(
            set.loaded()
                .map(|plugin| {
                    (
                        plugin.name().to_string(),
                        super::tool_runner::PluginFacts {
                            grants: plugin.info.grants.clone(),
                            process: plugin.info.capabilities.process.clone(),
                        },
                    )
                })
                .collect(),
        );
    }

    /// Register the tool a plugin's `file` declares.
    fn register_data_tool(
        &self,
        plugin: &str,
        file: &str,
        spec: super::tool_spec::ToolSpec,
    ) -> Result<(), String> {
        let owner = Owner::Plugin(plugin.to_string());
        let who = super::api::tools::Registrant {
            owner: owner.clone(),
            checked: vec![owner],
            source: format!("{plugin}/{file}"),
        };
        self.tool_registry().register_data(&who, spec)
    }

    /// Step 8 of plugins 2.4: no tool registers after this.
    pub fn freeze_tools(&self) {
        self.tool_registry().freeze();
    }

    /// Step 8 for everything a session takes once: its tools, its exec
    /// wrappers and its spawn backends. The timers the load made wait for
    /// the caller to accept the VM ([`LuaHost::start_timers`]): a VM a
    /// reload refuses starts none.
    pub fn freeze_registries(&self) {
        self.freeze_tools();
        self.api.exec.freeze();
        self.api.spawn.freeze();
    }
}

/// A mode that lists a rule id no rule has is an error of the mode's owner.
fn freeze_permissions(host: &LuaHost, set: &ResolvedSet, problems: &mut Vec<Problem>) {
    use rb_tools::permissions::EntryKind;
    let registry = host.registry();
    let registry = registry.lock().unwrap_or_else(|e| e.into_inner());
    for (mode, id) in registry.dangling_rule_ids() {
        let owner = Owner::from_key(registry.owner(EntryKind::Mode, &mode));
        let plugin = owner.plugin().map(str::to_string);
        let layer = match &plugin {
            Some(name) => set
                .get(name)
                .map_or(Layer::Plugin, |p| p.info.origin.layer()),
            None => config_layer(&owner),
        };
        problems.push((
            plugin.clone(),
            diagnostic(
                plugin.as_deref(),
                layer,
                Severity::Error,
                Phase::Freeze,
                None,
                format!(
                    "permission mode {mode} lists rule {id}, which no rule has. A call the mode \
                     judges fails until the rule is registered or taken out of the list"
                ),
            ),
        ));
    }
}

/// A name in `rb.opt.tools.disabled` that no tool has is an error of the
/// config that wrote it: a typo would otherwise leave the tool on.
fn freeze_disabled_tools(host: &LuaHost, problems: &mut Vec<Problem>) {
    for name in host.tool_registry().unknown_configured() {
        problems.push((
            None,
            diagnostic(
                None,
                Layer::User,
                Severity::Error,
                Phase::Freeze,
                None,
                format!(
                    "rb.opt.tools.disabled names {name}, which no tool has. The name is ignored; \
                     check the spelling, or enable the plugin that registers it"
                ),
            ),
        ));
    }
}

fn finish(mut set: ResolvedSet, problems: Vec<Problem>) -> ResolvedSet {
    for (plugin, diagnostic) in problems {
        set.push_diagnostic(plugin.as_deref(), diagnostic);
    }
    set
}

/// Run one of the user's or the project's config files as `owner`, with
/// `rb.plugins.setup` open for `layer`. `source` is the text to run, the
/// trusted bytes of a project's file; `None` reads the file, and a file that
/// is not there is no error. A file that fails stops where it failed and is
/// listed; the load goes on with what it declared up to there.
#[allow(clippy::too_many_arguments)]
fn run_init(
    host: &LuaHost,
    layer: Option<SpecLayer>,
    owner: &Owner,
    path: &Path,
    source: Option<&str>,
    loaded: &mut Vec<String>,
    errors: &mut Vec<ConfigError>,
    problems: &mut Vec<Problem>,
) {
    let read;
    let source = match source {
        Some(source) => source,
        None => {
            if !path.exists() {
                return;
            }
            match std::fs::read_to_string(path) {
                Ok(text) => {
                    read = text;
                    read.as_str()
                }
                Err(error) => {
                    errors.push(ConfigError {
                        path: path.to_string_lossy().to_string(),
                        message: error.to_string(),
                    });
                    return;
                }
            }
        }
    };
    if has_old_marker(source) {
        problems.push((
            None,
            diagnostic(
                None,
                config_layer(owner),
                Severity::Info,
                Phase::Load,
                Some(&path.to_string_lossy()),
                "the `-- rustbucket:config=1` line is a plain comment now: every file runs as code in \
                 every VM. Remove it"
                    .to_string(),
            ),
        ));
    }
    host.set_hook_owner(&owner.key());
    let spec = SpecApi::of(host.lua());
    spec.set_layer(layer);
    let ran = host.run_user_init(path, source);
    spec.set_layer(None);
    match ran {
        Ok(()) => loaded.push(path.to_string_lossy().to_string()),
        Err(error) => {
            let mut message = error.to_string();
            if layer.is_some() && message.contains("on the runtime path") {
                message.push_str(
                    "\ninit.lua runs before the plugins: their modules are on the path in \
                     after/init.lua and in the spec's init and config functions",
                );
            }
            let full = path.to_string_lossy().to_string();
            errors.push(ConfigError {
                message: plain_chunk_names(&rb_lua::runtime_path::expand_chunk_names(
                    host.lua(),
                    &message,
                    &[&full],
                )),
                path: full,
            });
        }
    }
}

/// Whether the first line that is not blank is the marker of the collector
/// that is gone.
fn has_old_marker(source: &str) -> bool {
    source
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .is_some_and(|line| {
            line.strip_prefix("--")
                .is_some_and(|rest| rest.trim_start().starts_with("rustbucket:config="))
        })
}

/// The `after/init.lua` beside an `init.lua`.
fn after_of(init: &Path) -> Option<PathBuf> {
    Some(init.parent()?.join("after").join("init.lua"))
}

/// What `rb.opt.claims` and `rb.opt.prompt.owner` of one layer's files name:
/// the claims of an enable layer, and the file that named each. An explicit
/// claim beats a `prompt.owner` of the same section.
fn option_claims(
    options: &CollectedConfig,
    layer: ConfigLayer,
    now: &str,
) -> (EnableLayer, BTreeMap<String, String>) {
    use rb_schema::config::patched;
    let mut declared = serde_json::json!({});
    let mut sources = BTreeMap::new();
    for patch in &options.patches {
        if patch.path == "prompt"
            && let Some(owners) = patch
                .value
                .get("owner")
                .and_then(serde_json::Value::as_object)
        {
            for (section, owner) in owners {
                let key = format!("prompt_replace:{section}");
                declared[&key] = owner.clone();
                sources.insert(key, patch.origin.source.clone());
            }
        }
    }
    for patch in &options.patches {
        if patch.path == "claims" {
            declared = patched(&declared, &patch.value);
            if let Some(keys) = patch.value.as_object() {
                for key in keys.keys() {
                    sources.insert(key.clone(), patch.origin.source.clone());
                }
            }
        }
    }
    let parsed = EnableLayer::claims(layer, Some(&declared), now);
    sources.retain(|key, _| parsed.claims.contains_key(key));
    (parsed, sources)
}

/// The enable layer one spec layer's fragments make: every plugin it names
/// is on unless its `enabled` or `cond` says no, and the plugins it names in
/// `dependencies` are on with it. Plus the plugins of its `dir` entries.
fn fold_spec(
    host: &LuaHost,
    specs: &[PluginSpec],
    layer: SpecLayer,
    config_dir: Option<&Path>,
    failed: &mut BTreeMap<String, String>,
    problems: &mut Vec<Problem>,
) -> (EnableLayer, Vec<Candidate>) {
    let lua = host.lua();
    let mut out = EnableLayer::empty(match layer {
        SpecLayer::User => ConfigLayer::User,
        SpecLayer::Project | SpecLayer::ProjectLocal => ConfigLayer::Project,
    });
    let mut candidates = Vec::new();
    let mut deps_on: Vec<String> = Vec::new();
    for spec in specs {
        let plugin = lua.create_table().and_then(|table| {
            table.set("name", spec.name.as_str())?;
            table.set("layer", layer.key())?;
            Ok(table)
        });
        let decided = plugin.and_then(|plugin| {
            host.vm.call_as(
                Root::new(owner_of(layer), format!("{} enabled", spec.name)),
                host.vm.budgets().load,
                "script budget exceeded",
                || spec.enabled(lua, &plugin),
            )
        });
        let (on, field) = match decided {
            Ok(decided) => decided,
            Err(error) => {
                failed.insert(spec.name.clone(), format!("{}: {error}", spec.name));
                (false, Some("enabled"))
            }
        };
        let source = spec.sources.last().cloned().unwrap_or_default();
        // Naming a plugin turns it on only where no layer said otherwise; a
        // layer decides when its fragment says `enabled` or `cond`, the last
        // such layer winning, as in lazy.nvim.
        let explicit = spec.enabled.is_some() || spec.cond.is_some() || field.is_some();
        out.entries.insert(
            spec.name.clone(),
            EnableEntry {
                enabled: explicit.then_some(on),
                hook_timeout_max_ms: spec.hook_timeout_max_ms,
                named: true,
                depends: spec.dependencies.clone(),
                source: field.map(|field| format!("`{field}` in {source}")),
            },
        );
        if on {
            deps_on.extend(spec.dependencies.iter().cloned());
        }
        if let Some((dir, _)) = &spec.dir {
            let path = expand_dir(dir, config_dir);
            if path.is_dir() {
                candidates.push(Candidate::dir(PluginOrigin::User, 1, &path));
            } else {
                problems.push((
                    Some(spec.name.clone()),
                    diagnostic(
                        Some(&spec.name),
                        layer_of(layer),
                        Severity::Error,
                        Phase::Resolve,
                        Some(&source),
                        format!("dir {} is not a directory", path.display()),
                    ),
                ));
            }
        }
    }
    for dep in deps_on {
        out.entries.entry(dep).or_insert_with(|| EnableEntry {
            named: true,
            ..EnableEntry::default()
        });
    }
    (out, candidates)
}

/// A spec's `dir`: `~/` is the home directory, and a relative path starts
/// at the user's config directory.
fn expand_dir(dir: &str, config_dir: Option<&Path>) -> PathBuf {
    if let Some(rest) = dir.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    let path = PathBuf::from(dir);
    match config_dir {
        Some(base) if path.is_relative() => base.join(path),
        _ => path,
    }
}

/// The fragments of one layer, merged.
fn layer_specs(spec: &SpecApi, layer: SpecLayer) -> Vec<PluginSpec> {
    let fragments: Vec<_> = spec
        .fragments()
        .into_iter()
        .filter(|fragment| fragment.layer == layer)
        .collect();
    rb_lua::plugin_spec::merge(&fragments)
}

/// The table a spec function gets for a plugin: its `PluginInfo`, and, for
/// `config`, `setup`, which runs the plugin's own setup.
fn plugin_table(host: &LuaHost, plugin: &ResolvedPlugin) -> mlua::Result<mlua::Table> {
    let info = serde_json::to_value(&plugin.info).unwrap_or_default();
    let mlua::Value::Table(table) = rb_lua::json::to_lua_plain(host.lua(), &info)? else {
        return host.lua().create_table();
    };
    Ok(table)
}

/// The options of every enabled plugin the spec names, final: what the
/// resolver merged with each fragment's `opts` on top. A value the schema
/// refuses is a warning and the key keeps what it had; an `opts` function
/// that fails costs the plugin.
fn apply_spec_opts(
    host: &LuaHost,
    set: &mut ResolvedSet,
    specs: &BTreeMap<String, PluginSpec>,
    failed: &mut BTreeMap<String, String>,
    problems: &mut Vec<Problem>,
) {
    for index in set.order.clone() {
        let plugin = &set.plugins[index];
        let Some(spec) = specs.get(plugin.name()) else {
            continue;
        };
        let manifest_specs = plugin
            .manifest
            .as_ref()
            .map(|m| m.config.clone())
            .unwrap_or_default();
        let mut found = Vec::new();
        let result = plugin_table(host, plugin).and_then(|table| {
            host.vm.call_as(
                // Each opts function runs as its own fragment's layer.
                Root::new(Owner::Host, format!("{} opts", spec.name)),
                host.vm.budgets().load,
                "script budget exceeded",
                || {
                    spec.final_opts(
                        host.lua(),
                        &table,
                        &manifest_specs,
                        plugin.options.clone(),
                        &mut found,
                    )
                },
            )
        });
        let name = plugin.name().to_string();
        for problem in found {
            // The layer of a problem is where the spec was written:
            // `init.lua:12`, or `module plugins.git`.
            let (file, line) = match problem.layer.rsplit_once(':') {
                Some((file, line)) => match line.parse::<u32>() {
                    Ok(line) => (file, Some(line)),
                    Err(_) => (problem.layer.as_str(), None),
                },
                None => (problem.layer.as_str(), None),
            };
            let mut entry = diagnostic(
                Some(&name),
                layer_of(
                    spec.opts
                        .iter()
                        .find(|(_, source, _)| *source == problem.layer)
                        .map_or(SpecLayer::User, |(layer, ..)| *layer),
                ),
                if problem.error {
                    Severity::Error
                } else {
                    Severity::Warning
                },
                Phase::Resolve,
                Some(file),
                problem.message,
            );
            entry.line = line;
            problems.push((Some(name.clone()), entry));
        }
        let plugin = &mut set.plugins[index];
        plugin.info.spec_keys = spec.keys.as_ref().map(|keys| {
            keys.iter()
                .flat_map(rb_lua::plugin_spec::SpecKey::info)
                .collect()
        });
        match result {
            Ok(all) => {
                let (public, fn_opts) = rb_lua::plugin_options::public_split(&manifest_specs, &all);
                plugin.info.opts = serde_json::Value::Object(public);
                plugin.info.fn_opts = fn_opts;
                plugin.options = all;
            }
            Err(error) => {
                failed.insert(name.clone(), format!("{name} opts: {error}"));
            }
        }
    }
}

/// Run a plugin's `init` or `config` from the spec as the layer that wrote
/// it.
fn call_spec(
    host: &LuaHost,
    layer: SpecLayer,
    label: String,
    run: impl FnOnce() -> mlua::Result<()>,
) -> mlua::Result<()> {
    let owner = owner_of(layer);
    host.set_hook_owner(&owner.key());
    let _window = host.vm.open_registration(owner.clone());
    host.vm.call_as(
        Root::new(owner, label),
        host.vm.budgets().load,
        "script budget exceeded",
        run,
    )
}

/// The plugin's `config`, which every VM runs, or its own setup when the
/// spec gives none.
fn configure(host: &LuaHost, plugin: &ResolvedPlugin, spec: Option<&PluginSpec>) -> Result<()> {
    let config = spec.and_then(|spec| spec.config.as_ref());
    let Some((layer, function)) = config.map(|(layer, function)| (*layer, function)) else {
        return host.run_plugin_setup(plugin.name());
    };
    let name = plugin.name();
    let api = PluginApi::of(host.lua());
    call_spec(host, layer, format!("{name} config"), || {
        let table = plugin_table(host, plugin)?;
        table.set("setup", host.plugin_setup(&api, name)?)?;
        let opts = rb_lua::opt_value::opts_to_lua(
            host.lua(),
            &serde_json::Value::Object(plugin.options.clone()),
        )?;
        function.call::<()>((table, opts))
    })
    .map_err(|e| anyhow::anyhow!("{name} config: {e}"))
}

/// Whether the plugin `plugin`, which did not load, would have registered
/// `target`: its manifest names it (a grant id, an action), the target
/// carries the plugin's name, or a Lua file of the plugin mentions it.
/// Nothing of a plugin that failed ran to the end, so the files are the
/// record of what it declares.
fn plugin_could_name(set: &ResolvedSet, plugin: &str, target: &str) -> bool {
    let Some(found) = set.get(plugin) else {
        return false;
    };
    if found
        .info
        .grants
        .iter()
        .filter_map(|g| g.id.as_deref())
        .chain(found.info.actions.iter().map(String::as_str))
        .any(|id| id == target)
    {
        return true;
    }
    let stem = plugin.replace('-', "_");
    let prefixed = |name: &str| {
        target == name
            || target
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with(['.', '_', ':', '-']))
    };
    if prefixed(plugin) || prefixed(&stem) {
        return true;
    }
    let literals = [
        format!("'{target}'"),
        format!("\"{target}\""),
        format!("[[{target}]]"),
    ];
    fn scan(dir: &Path, literals: &[String], depth: usize) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                depth < 6 && scan(&path, literals, depth + 1)
            } else {
                path.extension().is_some_and(|ext| ext == "lua")
                    && std::fs::read_to_string(&path).is_ok_and(|text| {
                        text.lines()
                            .filter(|l| !l.trim_start().starts_with("--"))
                            .any(|line| literals.iter().any(|lit| line.contains(lit.as_str())))
                    })
            }
        })
    }
    found
        .dir
        .as_deref()
        .is_some_and(|dir| scan(dir, &literals, 0))
}

/// Apply what the files set in `rb.opt`, in the order they set it. An
/// option that does not apply is an error of the file that set it, listed
/// with the files that failed; one a plugin set is the plugin's. The rest
/// applies.
fn apply_options(
    host: &LuaHost,
    batches: &[CollectedConfig],
    errors: &mut Vec<ConfigError>,
    problems: &mut Vec<Problem>,
) {
    for batch in batches {
        for patch in &batch.patches {
            let single = CollectedConfig::single(batch, patch.clone());
            let (message, dropped) = match host.apply_options(&single) {
                Ok(dropped) => (None, dropped),
                Err(error) => (Some(format!("rb.opt.{}: {error}", patch.path)), Vec::new()),
            };
            for item in dropped {
                errors.push(ConfigError {
                    path: patch.origin.source.clone(),
                    message: format!("rb.opt.{item}"),
                });
            }
            let Some(message) = message else { continue };
            match &patch.origin.authority {
                ConfigAuthority::Plugin(name) => problems.push((
                    Some(name.clone()),
                    diagnostic(
                        Some(name),
                        Layer::Plugin,
                        Severity::Error,
                        Phase::Freeze,
                        Some(&patch.origin.source),
                        message,
                    ),
                )),
                _ => errors.push(ConfigError {
                    path: patch.origin.source.clone(),
                    message,
                }),
            }
        }
    }
}

/// Lua names a chunk loaded from text `[string "name"]`; the files here are
/// named by their path, so the line reads `path:12:` as it does everywhere
/// else.
fn plain_chunk_names(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("[string \"") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "[string \"".len()..];
        match after.find("\"]") {
            Some(end) => {
                out.push_str(&after[..end]);
                rest = &after[end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// The globs the plugins the user's files enable treat as project code:
/// what `rustbucket trust` hashes besides the project's own files. It runs the
/// user's files in a VM of its own and loads no plugin.
pub fn project_code(discovery: &Discovery, user_init: Option<&Path>) -> Result<Vec<String>> {
    let host = LuaHost::new()?;
    let _loading = host.vm.hold_loading();
    let user_dir = user_init
        .and_then(Path::parent)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(Path::to_path_buf);
    let runtime = runtime_of(&discovery.resolve_runtime());
    make_envs(
        &host,
        &runtime,
        &mut BTreeMap::new(),
        &mut BTreeSet::new(),
        &mut Vec::new(),
    );
    let roots = runtime.module_roots(
        user_dir
            .iter()
            .map(|dir| (PluginRoot::Config(dir.clone()), "user"))
            .collect(),
    );
    host.set_module_roots(roots)?;
    let (mut ignored, mut errors, mut problems) = (Vec::new(), Vec::new(), Vec::new());
    if let Some(path) = user_init {
        run_init(
            &host,
            Some(SpecLayer::User),
            &Owner::User,
            path,
            None,
            &mut ignored,
            &mut errors,
            &mut problems,
        );
    }
    if let Some(dir) = user_dir.as_deref()
        && let Ok(file) = rb_lua::settings::read(dir)
    {
        rb_lua::settings::apply_plugins(host.lua(), &file).map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    let mut failed = BTreeMap::new();
    let (layer, extra) = fold_spec(
        &host,
        &layer_specs(&SpecApi::of(host.lua()), SpecLayer::User),
        SpecLayer::User,
        user_dir.as_deref(),
        &mut failed,
        &mut problems,
    );
    Ok(project_code_globs(
        &discovery.resolve_with(vec![layer], &extra),
    ))
}

fn pass(plan: &LoadPlan<'_>, bind: &dyn Fn(&LuaHost)) -> Result<Loaded> {
    let daemon = plan.kind == VmKind::Daemon;
    let now = plan.discovery.now.clone();
    let host = if daemon {
        LuaHost::daemon()?
    } else {
        LuaHost::new()?
    };
    bind(&host);
    let mut context = plan.context.clone();
    host.set_context(context.clone());
    host.set_exec(plan.exec.clone());
    // An effect raises from here to the freeze, setups and `config`
    // functions included.
    let loading = host.vm.hold_loading();
    let live = rb_lua::config::LiveOptions::of(host.lua())
        .ok_or_else(|| anyhow::anyhow!("the VM has no rb.opt"))?;
    let spec = SpecApi::of(host.lua());
    let mut problems: Vec<Problem> = Vec::new();
    let mut loaded_paths = Vec::new();
    let mut init_errors = Vec::new();
    let mut batches: Vec<CollectedConfig> = Vec::new();
    // Plugins the spec could not decide or set up, with why.
    let mut spec_failed: BTreeMap<String, String> = BTreeMap::new();

    // Step 2. The user's files see the user's config directory only: the
    // plugins are not resolved yet.
    let user_dir = plan
        .user_init
        .and_then(Path::parent)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(Path::to_path_buf);
    let mut config_roots: Vec<(PluginRoot, &str)> = user_dir
        .iter()
        .map(|dir| (PluginRoot::Config(dir.clone()), "user"))
        .collect();
    let mut approved: Option<rb_lua::runtime_path::ApprovedSources> = None;
    let mut failed: BTreeSet<String> = BTreeSet::new();
    // The runtime's modules are on the path from the start, as
    // `$VIMRUNTIME/lua` is, each running in its component's environment.
    let bundled = runtime_of(&plan.discovery.resolve_runtime());
    let mut made_envs = BTreeMap::new();
    make_envs(
        &host,
        &bundled,
        &mut made_envs,
        &mut BTreeSet::new(),
        &mut Vec::new(),
    );
    let roots_now = |config_roots: &[(PluginRoot, &str)],
                     set: &ResolvedSet,
                     approved: &Option<rb_lua::runtime_path::ApprovedSources>|
     -> Result<()> {
        let mut roots = set.module_roots(config_roots.to_vec());
        if let Some(approved) = approved {
            for root in &mut roots {
                if root.origin == "project" {
                    root.approved = Some(approved.clone());
                }
            }
        }
        host.set_module_roots(roots)
    };
    roots_now(&config_roots, &bundled, &approved)?;
    spec.add_found(found_names(&plan.discovery.candidates));
    if let Some(path) = plan.user_init {
        run_init(
            &host,
            Some(SpecLayer::User),
            &Owner::User,
            path,
            None,
            &mut loaded_paths,
            &mut init_errors,
            &mut problems,
        );
    }
    // The values the UI saved, over what the user's files set and under the
    // project's.
    let mut settings_hidden = Vec::new();
    if let Some(dir) = &user_dir {
        match rb_lua::settings::read(dir) {
            Ok(file) => {
                let mut applied = rb_lua::settings::apply(&live, &file);
                if let Err(error) = rb_lua::settings::apply_plugins(host.lua(), &file) {
                    applied.errors.push(error.to_string());
                }
                let path = rb_lua::settings::path(dir).to_string_lossy().into_owned();
                init_errors.extend(applied.errors.into_iter().map(|message| ConfigError {
                    path: path.clone(),
                    message,
                }));
                settings_hidden = applied.hidden;
            }
            Err(message) => init_errors.push(ConfigError {
                path: rb_lua::settings::path(dir).to_string_lossy().into_owned(),
                message,
            }),
        }
    }
    let user_options = live.take();
    let (user_layer, mut extra) = fold_spec(
        &host,
        &layer_specs(&spec, SpecLayer::User),
        SpecLayer::User,
        user_dir.as_deref(),
        &mut spec_failed,
        &mut problems,
    );
    let (user_claims, mut claim_sources) = option_claims(&user_options, ConfigLayer::User, &now);
    batches.push(user_options);
    let mut layers = vec![user_layer];
    layers.push(user_claims);
    // Step 2b. The project, as the plugins the user's files enable see it.
    let user_set = plan.discovery.resolve_with(layers.clone(), &extra);
    // The grants the user's spec gives, as `rustbucket run --grant` does, to the
    // plugins of the user's own set. They go ahead of the answers on file,
    // so a refusal on a card does not undo what the user wrote. A project's
    // spec cannot give any.
    let discovery = plan.discovery.with_approvals_first(spec_grants(
        &layer_specs(&spec, SpecLayer::User),
        &user_set,
        &mut init_errors,
    ));
    let project_code = project_code_globs(&user_set);
    let mut trust = WorkspaceTrust::default();
    // The trusted project's `after/init.lua`, by path and with the bytes
    // trust hashed: it runs whether or not the project has an `init.lua`.
    let mut project_after: Option<(PathBuf, String)> = None;
    // What a `rb.trust` line that trusts the project has to say about it.
    let mut trust_notice = None;
    if !daemon && let Some(project) = plan.project {
        let (rb_dir, project_init) = match project {
            ProjectPlan::Assess {
                cwd,
                trust: store,
                run_trust,
            } => {
                let config_trusts = super::api::trust::ConfigTrusts::of(host.lua());
                let roots: Vec<PathBuf> = config_trusts
                    .list()
                    .into_iter()
                    .map(|trust| trust.root)
                    .collect();
                trust = WorkspaceTrust::assess(cwd, store, run_trust, &project_code, &roots);
                if trust.trusted_by_config() {
                    trust_notice = config_trust_notice(&trust, &config_trusts, store, &now);
                }
                if trust.allows() {
                    approved = Some(trust.approved_sources().clone());
                    // The project's `rb.store` is named by the directory
                    // trust keeps its record under, so two workspaces never
                    // share one.
                    context.project_dir = Some(trust.root().to_path_buf());
                    (trust.rb_dir().map(Path::to_path_buf), trust.project_init())
                } else {
                    (None, None)
                }
            }
            ProjectPlan::Trusted(init) => {
                approved = Some(init.approved.clone());
                (
                    init.path.parent().map(Path::to_path_buf),
                    Some(ProjectInit {
                        path: init.path.to_path_buf(),
                        source: init.source.to_string(),
                        approved: init.approved.clone(),
                    }),
                )
            }
        };
        host.set_context(context.clone());
        if let Some(rb_dir) = rb_dir {
            let after = rb_dir.join("after").join("init.lua");
            if let Some(bytes) = approved.as_ref().and_then(|approved| approved.get(&after)) {
                project_after = Some((after, String::from_utf8_lossy(bytes).into_owned()));
            }
            let project_candidates = discover_project(&rb_dir).candidates;
            spec.add_found(found_names(&project_candidates));
            extra.extend(project_candidates);
            config_roots.insert(0, (PluginRoot::Config(rb_dir), "project"));
            roots_now(&config_roots, &bundled, &approved)?;
        }
        if let Some(init) = project_init {
            run_init(
                &host,
                Some(SpecLayer::Project),
                &Owner::Project,
                &init.path,
                Some(&init.source),
                &mut loaded_paths,
                &mut init_errors,
                &mut problems,
            );
        }
        if let Some(local) = trust.local_init() {
            run_init(
                &host,
                Some(SpecLayer::ProjectLocal),
                &Owner::Project,
                &local.path,
                Some(&local.source),
                &mut loaded_paths,
                &mut init_errors,
                &mut problems,
            );
        }
        let project_options = live.take();
        for layer in [SpecLayer::Project, SpecLayer::ProjectLocal] {
            let (folded, _) = fold_spec(
                &host,
                &layer_specs(&spec, layer),
                layer,
                None,
                &mut spec_failed,
                &mut problems,
            );
            layers.push(folded);
        }
        let (claims, sources) = option_claims(&project_options, ConfigLayer::Project, &now);
        layers.push(claims);
        claim_sources.extend(sources);
        batches.push(project_options);
    }

    // Step 2c. Resolve. Nothing of a plugin has run. The runtime's options
    // are what the files left in `rb.opt`.
    spec_problems(&spec, &mut init_errors);
    for (path, message) in super::api::problems::ConfigProblems::of(host.lua()).take() {
        init_errors.push(ConfigError { path, message });
    }
    let effective = live.effective();
    layers.push(runtime_toggles(&effective));
    let mut set = discovery.resolve_with(layers.clone(), &extra);
    runtime_options(&mut set, &effective);
    warn_runtime_shadows(&mut set, &bundled);
    set.diagnostics.extend(trust_notice);
    // A project plugin's tree hash, which the UI checks the files it runs
    // against, is of the bytes trust approved, not of the disk now.
    for plugin in &mut set.plugins {
        if let (PluginOrigin::Project { .. }, Some(dir)) = (&plugin.info.origin, &plugin.dir) {
            plugin.info.tree_hash = if trust.allows() {
                trust.tree_hash(dir)
            } else {
                approved.as_ref().and_then(|approved| {
                    crate::plugins::snapshot_tree_hash(dir, approved, &BTreeMap::new())
                })
            };
        }
    }
    let mut claims = BTreeMap::new();
    for layer in &layers {
        for (key, owner) in &layer.claims {
            if let Some(source) = claim_sources.get(key) {
                claims.insert(key.clone(), (owner.clone(), source.clone()));
            }
        }
    }
    set.config_claims = claims;
    for (path, message) in set.drop_unheld_config_claims() {
        init_errors.push(ConfigError { path, message });
    }
    let specs: BTreeMap<String, PluginSpec> = spec
        .merged()
        .into_iter()
        .map(|spec| (spec.name.clone(), spec))
        .collect();
    apply_spec_opts(&host, &mut set, &specs, &mut spec_failed, &mut problems);
    roots_now(&config_roots, &set, &approved)?;
    let api = PluginApi::of(host.lua());
    api.set_plugins(known_plugins(&set));
    host.set_plugin_facts(&set);
    host.set_prompt_facts(&set);
    if !daemon {
        let mut skill_roots = plan.skills.clone();
        skill_roots.plugins = set.skill_dirs();
        host.skills()
            .set_base(skill_roots, plan.cwd.map(Path::to_path_buf));
    }
    // A spec function that failed (opts, enabled, cond) fails its plugin
    // as a setup does.
    for (name, message) in std::mem::take(&mut spec_failed) {
        if let Some(plugin) = set.get(&name) {
            fail(
                plugin,
                None,
                Phase::Setup,
                message,
                &mut failed,
                &mut problems,
            );
        }
    }

    make_envs(&host, &set, &mut made_envs, &mut failed, &mut problems);

    // Step 4. Every `init`, before any plugin loads.
    for plugin in set.loaded() {
        let Some(spec) = specs.get(plugin.name()) else {
            continue;
        };
        let Some((layer, init)) = &spec.init else {
            continue;
        };
        if failed.contains(plugin.name()) {
            continue;
        }
        let ran = plugin_table(&host, plugin).and_then(|table| {
            call_spec(&host, *layer, format!("{} init", plugin.name()), || {
                init.call::<()>(table)
            })
        });
        if let Err(error) = ran {
            let message = format!("{} init: {error}", plugin.name());
            fail(
                plugin,
                None,
                Phase::Setup,
                message,
                &mut failed,
                &mut problems,
            );
        }
    }

    // Step 5. Per plugin, in dependency order.
    for plugin in set.loaded() {
        if failed.contains(plugin.name()) {
            continue;
        }
        if daemon {
            run_scripts(&host, plugin, "service", &mut failed, &mut problems);
        } else {
            load_declared(&host, plugin, &mut problems);
            register_data_tools(&host, plugin, &mut problems);
            register_prompt_files(&host, plugin, &mut problems);
            run_scripts(&host, plugin, "plugin", &mut failed, &mut problems);
        }
        if failed.contains(plugin.name()) {
            continue;
        }
        if let Err(error) = configure(&host, plugin, specs.get(plugin.name())) {
            fail(
                plugin,
                None,
                Phase::Setup,
                error.to_string(),
                &mut failed,
                &mut problems,
            );
        }
    }

    // What the init files did to what the plugins registered.
    let failed_now: BTreeSet<String> = failed.iter().chain(spec_failed.keys()).cloned().collect();
    let could_have = |plugin: &str, target: &str| plugin_could_name(&set, plugin, target);
    host.apply_intents(&mut init_errors, &failed_now, &could_have, &mut problems);

    // Step 6.
    let after_dir = if daemon {
        "after/service"
    } else {
        "after/plugin"
    };
    for plugin in set.loaded() {
        run_scripts(&host, plugin, after_dir, &mut failed, &mut problems);
    }
    if let Some(path) = plan.user_init.and_then(after_of) {
        run_init(
            &host,
            None,
            &Owner::User,
            &path,
            None,
            &mut loaded_paths,
            &mut init_errors,
            &mut problems,
        );
    }
    if let Some((path, source)) = &project_after {
        run_init(
            &host,
            None,
            &Owner::Project,
            path,
            Some(source),
            &mut loaded_paths,
            &mut init_errors,
            &mut problems,
        );
    }

    // Step 7. The options apply now that what they patch is registered.
    batches.push(live.take());
    apply_options(&host, &batches, &mut init_errors, &mut problems);
    for (path, message) in super::providers_models::take_reports(host.lua()) {
        init_errors.push(ConfigError { path, message });
    }
    // What the files' deferred calls refused, applied above.
    for (path, message) in super::api::problems::ConfigProblems::of(host.lua()).take() {
        init_errors.push(ConfigError { path, message });
    }
    live.set_open(false);
    // The registries are complete: a mode that lists a rule nobody
    // registered is found now, not at the first call it would judge.
    freeze_permissions(&host, &set, &mut problems);
    freeze_disabled_tools(&host, &mut problems);
    for plugin in &mut set.plugins {
        plugin.info.overrides = super::api::authority::overrides_of(host.lua(), plugin.name());
    }
    let skill_roots = host.skills().registered();
    drop(loading);
    // Step 8: the session takes its tools and its prompt sections once.
    host.freeze_registries();
    let prompt = host.freeze_prompt(&mut problems);
    if host.kind() == rb_lua::doc::VmKind::Session {
        // A name nothing answers to switches nothing off, which is what the
        // user wanted of a command that is not there: say it quietly. The
        // runtime's `compact` is gone when its component is off.
        for message in host.commands().settle() {
            problems.push((
                None,
                diagnostic(
                    None,
                    Layer::User,
                    Severity::Info,
                    Phase::Freeze,
                    None,
                    message,
                ),
            ));
        }
    }
    let set = finish(set, problems);
    rb_lua::diag::set_facts(
        host.lua(),
        load_facts(&set, &loaded_paths, &init_errors, &trust),
    );
    Ok(Loaded {
        host,
        set,
        loaded_paths,
        init_errors,
        skill_roots,
        prompt,
        trust,
        project_code,
        settings_hidden,
    })
}

/// What `rb.diag.facts()` answers: the files that ran and failed, the
/// problems of the set itself, which plugins declare options, and the
/// project's trust. The health checks read it; nothing else does.
fn load_facts(
    set: &ResolvedSet,
    loaded_paths: &[String],
    init_errors: &[ConfigError],
    trust: &WorkspaceTrust,
) -> serde_json::Value {
    let plugins: Vec<serde_json::Value> = set
        .plugins
        .iter()
        .map(|plugin| {
            let info = &plugin.info;
            // A component of the runtime keeps its modules under `rb.`, as
            // `require("rb.todo.list")` has them. A plugin owns its top-level
            // name.
            let health = match plugin.manifest.as_ref() {
                Some(manifest) if manifest.health.is_some() => manifest.health_module(),
                _ if info.origin.is_runtime() => {
                    format!("rb.{}.health", info.name.replace('-', "_"))
                }
                Some(manifest) => manifest.health_module(),
                None => format!("{}.health", info.name.replace('-', "_")),
            };
            serde_json::json!({
                "name": info.name,
                "version": info.version,
                "origin": info.origin,
                "enabled": info.enabled,
                "disabled_reason": info.disabled_reason,
                "diagnostics": info.diagnostics,
                "declares_config": plugin
                    .manifest
                    .as_ref()
                    .is_some_and(|manifest| !manifest.config.is_empty()),
                "halves": info.halves,
                "health": health,
            })
        })
        .collect();
    serde_json::json!({
        "files": loaded_paths,
        "errors": init_errors
            .iter()
            .map(|e| serde_json::json!({ "path": e.path, "message": e.message }))
            .collect::<Vec<_>>(),
        "diagnostics": set.diagnostics,
        "plugins": plugins,
        "trust": {
            "state": format!("{:?}", trust.state()),
            "root": trust.root().to_string_lossy(),
            "items": trust.items(),
        },
    })
}

impl LuaHost {
    /// Load a resolved set into this host with no user files: the module
    /// roots, then per plugin its files, its `plugin/` scripts and its
    /// setup, then the `after/plugin/` scripts. Any failure is an error.
    /// [`load_policy`] and the tests use it.
    ///
    /// [`load_policy`]: super::policy::load_policy
    pub fn load_set(&self, set: &ResolvedSet) -> Result<()> {
        self.set_module_roots(set.module_roots(Vec::new()))?;
        PluginApi::of(self.lua()).set_plugins(known_plugins(set));
        self.set_plugin_facts(set);
        self.set_prompt_facts(set);
        let mut failed = BTreeSet::new();
        let mut problems = Vec::new();
        make_envs(self, set, &mut BTreeMap::new(), &mut failed, &mut problems);
        for plugin in set.loaded() {
            if failed.contains(plugin.name()) {
                continue;
            }
            load_declared(self, plugin, &mut problems);
            register_data_tools(self, plugin, &mut problems);
            register_prompt_files(self, plugin, &mut problems);
            run_scripts(self, plugin, "plugin", &mut failed, &mut problems);
            if !failed.contains(plugin.name()) {
                self.run_plugin_setup(plugin.name())?;
            }
        }
        for plugin in set.loaded() {
            run_scripts(self, plugin, "after/plugin", &mut failed, &mut problems);
        }
        // What runs next is the user's, never the last plugin's.
        self.set_hook_owner("user");
        match problems.into_iter().next() {
            Some((_, problem)) => Err(anyhow::anyhow!("{}", problem.message)),
            None => Ok(()),
        }
    }
}
