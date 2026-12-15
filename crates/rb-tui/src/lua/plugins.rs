//! The UI VM's plugins (plugins 2.4, 7.2 and A16).
//!
//! The daemon reports the plugin set: names, enablement, order and options.
//! This client finds the files itself. A bundled plugin's `ui/` half comes
//! from the bundle embedded in this binary, a user plugin's from this
//! machine's config directory, and a plugin a session was opened with from
//! the directory it names. The daemon never hands over code to run.
//!
//! The order inside the UI VM (overhaul decisions 3 to 5):
//!
//! 1. The user's `init.lua` and what it requires run first, in this VM, with
//!    `rb.ui` live and the other VMs' namespaces present and inert. The
//!    values of the user's `settings.json` apply over it (`rb_lua::settings`).
//! 2. The project's `.rustbucket/init.lua` and `.rustbucket/init.local.lua`, from the bytes
//!    the daemon trusted, when the session has a trusted project.
//! 3. Resolve. The daemon's plugin set stands; what this VM works out from
//!    the spec is checked against it and a difference is a diagnostic.
//! 4. Every spec `init`.
//! 5. Each plugin in dependency order: its `ui/*.lua`, then its `config` (or
//!    its own setup with the final options).
//! 6. `rb.opt.ui.*`, then the calls the files made that name something a
//!    plugin registers.
//! 7. Every plugin's `after/ui/*.lua`, then the keys: manifest `keys` at the
//!    plugin's rank, spec `keys` at the rank of the layer that wrote them.
//! 8. The user's `after/init.lua`, then the project's, each as its own layer;
//!    `rb.opt.ui.*` and the deferred calls once more; then the freeze.
//!
//! There is no second pass: nothing turns a plugin off once it has loaded.

use super::*;
use mlua::Function;
use rb_lua::plugin_api::{KnownPlugin, PluginApi};
use rb_lua::plugin_spec::{KeyRhs, PluginSpec, SpecApi, SpecLayer};
use rb_lua::{ModuleRoot, Owner as LuaOwner, PluginModules, PluginRoot, Rank, Root};
use rb_schema::plugin::{PluginInfo, PluginKey, PluginOrigin, ProjectConfig};
use serde_json::{Map, Value as Json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// The files embedded in the binary: `<plugin>/<path in the plugin>` and the
/// text. `crates/rustbucket/build.rs` writes the table.
pub type Bundle = &'static [(&'static str, &'static str)];

/// A plugin this client loads: what the daemon reported and where this
/// client reads its files.
#[derive(Clone, Debug)]
pub struct UiPlugin {
    pub info: PluginInfo,
    pub root: PluginRoot,
}

impl UiPlugin {
    pub fn name(&self) -> &str {
        &self.info.name
    }

    fn rank(&self) -> Rank {
        match self.info.origin {
            PluginOrigin::Runtime | PluginOrigin::Bundled => Rank::Bundled,
            PluginOrigin::Installed { .. } => Rank::Installed,
            PluginOrigin::User => Rank::User,
            PluginOrigin::Project { .. } => Rank::Project,
            PluginOrigin::Session => Rank::Session,
        }
    }

    /// Where the plugin was found, for ranking what it registers.
    fn root_kind(&self) -> crate::claims::PluginRootKind {
        root_kind_of(&self.info.origin)
    }

    /// What decides whether two sets build the same UI: each plugin's
    /// identity and options. The UI VM is kept when the keys of the set it
    /// was built from and of the set a session reports are equal.
    fn key(&self) -> Json {
        serde_json::json!([
            self.info.name,
            self.info.version,
            self.info.origin,
            self.info.root,
            self.info.tree_hash,
            self.info.opts,
            self.info.keys,
            self.info.spec_keys,
        ])
    }

    fn chunk(&self, rel: &str) -> String {
        let rev = match &self.info.origin {
            PluginOrigin::Installed { rev } => rev.as_str(),
            _ => "",
        };
        rb_lua::plugins::chunk_name(self.rank(), self.name(), rev, rel)
    }
}

fn root_kind_of(origin: &PluginOrigin) -> crate::claims::PluginRootKind {
    use crate::claims::PluginRootKind;
    match origin {
        PluginOrigin::Runtime | PluginOrigin::Bundled => PluginRootKind::Bundled,
        PluginOrigin::Installed { .. } | PluginOrigin::User => PluginRootKind::User,
        PluginOrigin::Project { .. } => PluginRootKind::Project,
        PluginOrigin::Session => PluginRootKind::Session,
    }
}

/// The identity of a set of UI plugins, in load order.
pub fn plugin_set_key(plugins: &[UiPlugin]) -> Json {
    Json::Array(plugins.iter().map(UiPlugin::key).collect())
}

/// Where this client finds plugin files.
#[derive(Clone, Debug)]
pub struct UiPluginSources {
    /// The bundle this binary embeds.
    pub bundle: Bundle,
    /// The user's config directory, which holds `plugins/`.
    pub config_dir: PathBuf,
}

/// Something wrong with a plugin or a user file, found while loading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiLoadProblem {
    pub plugin: Option<String>,
    /// The file in the plugin, or the chunk of the user's file.
    pub file: Option<String>,
    pub message: String,
    pub error: bool,
}

impl UiPluginSources {
    /// The plugins of `infos` this client loads: enabled, with a UI half, in
    /// the order given, and the runtime components that are off, whose
    /// modules stay on the path. A plugin whose files this machine does not
    /// have is left out and reported.
    pub fn resolve(&self, infos: &[PluginInfo]) -> (Vec<UiPlugin>, Vec<UiLoadProblem>) {
        let mut plugins = Vec::new();
        let mut problems = Vec::new();
        // A runtime component that is off stays on the module path, as in
        // the other VMs: it comes along, and the loader runs none of it.
        for info in infos
            .iter()
            .filter(|i| (i.enabled || i.origin.is_runtime()) && i.halves.ui)
        {
            let root = match &info.origin {
                PluginOrigin::Runtime | PluginOrigin::Bundled => {
                    let prefix = rb_lua::plugins::bundle_prefix(&info.origin, &info.name);
                    let present = self
                        .bundle
                        .iter()
                        .any(|(path, _)| path.starts_with(&prefix));
                    present.then(|| PluginRoot::embedded_under(self.bundle, prefix))
                }
                PluginOrigin::User => {
                    let dir = self.config_dir.join("plugins").join(&info.name);
                    dir.is_dir().then_some(PluginRoot::Dir(dir))
                }
                // The project's `.rustbucket/plugins/<name>`: the daemon trusted the
                // bytes it hashed, so the bytes this client runs are checked
                // against that hash and held in memory. A file that changed
                // since is not run.
                PluginOrigin::Project { .. } => {
                    match verified_tree(Path::new(&info.root), info.tree_hash.as_deref()) {
                        Ok(files) => Some(PluginRoot::Owned(std::sync::Arc::new(files))),
                        Err(why) => {
                            problems.push(UiLoadProblem {
                                plugin: Some(info.name.clone()),
                                file: None,
                                message: format!(
                                    "the UI half of project plugin {} is not loaded: {why}",
                                    info.name
                                ),
                                error: true,
                            });
                            continue;
                        }
                    }
                }
                // The directory a session was opened with. The client's own
                // trust question is the item that adds more roots.
                PluginOrigin::Session => {
                    let dir = PathBuf::from(&info.root);
                    dir.is_dir().then_some(PluginRoot::Dir(dir))
                }
                PluginOrigin::Installed { .. } => None,
            };
            match root {
                Some(root) => plugins.push(UiPlugin {
                    info: info.clone(),
                    root,
                }),
                None => problems.push(UiLoadProblem {
                    plugin: Some(info.name.clone()),
                    file: None,
                    message: format!(
                        "the UI half of {} plugin {} is not on this machine ({}), so it is not loaded",
                        info.origin.word(),
                        info.name,
                        info.root
                    ),
                    error: false,
                }),
            }
        }
        // A plugin of the user's, the project's or the session's named `ui`
        // replaced the runtime's, which the daemon's set no longer lists. It
        // stands by, off, right after it: it loads in the replacement's place
        // when the replacement is off and nothing else lays the screen out.
        // The replacement may be off, and then the set does not bring it:
        // the runtime's goes after themes, where it loads by itself.
        if !infos
            .iter()
            .any(|i| i.name == "ui" && i.origin.is_runtime())
            && let Some(replacement) = infos
                .iter()
                .find(|i| i.name == "ui" && !i.origin.is_runtime())
            && let Some(mut runtime) = self
                .bundled()
                .into_iter()
                .find(|p| p.name() == "ui" && p.info.origin.is_runtime())
        {
            runtime.info.enabled = false;
            runtime.info.disabled_reason = Some(format!(
                "replaced by the {} plugin ui",
                replacement.origin.word()
            ));
            let at = plugins
                .iter()
                .position(|p| p.name() == "ui")
                .or_else(|| plugins.iter().position(|p| p.name() == "themes"))
                .map_or(0, |at| at + 1);
            plugins.insert(at, runtime);
        }
        (plugins, problems)
    }

    /// The UI plugins this binary embeds, for a client whose daemon reported
    /// no plugin set: every bundled plugin with a `ui/` half, each after what
    /// it depends on, and otherwise by name.
    pub fn bundled(&self) -> Vec<UiPlugin> {
        bundled_ui_plugins(self.bundle)
    }
}

/// The files of the plugin directory `dir`, read once and checked against
/// the hash the daemon computed over the same tree (the rule of
/// `rb_script::plugins::tree_hash`: sorted relative paths and contents, a
/// link by its target, no `.git`). Only text files are kept. The bytes that
/// were hashed are the bytes returned, so nothing is read again afterwards.
fn verified_tree(
    dir: &Path,
    expected: Option<&str>,
) -> std::result::Result<BTreeMap<String, String>, String> {
    use sha2::{Digest, Sha256};
    const MAX_FILES: usize = 5_000;
    const MAX_BYTES: u64 = 16 << 20;
    let expected = expected.ok_or("the daemon sent no hash to check its files against")?;
    fn walk(
        root: &Path,
        dir: &Path,
        out: &mut Vec<(String, PathBuf)>,
        bytes: &mut u64,
    ) -> Option<()> {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            let kind = entry.file_type().ok()?;
            if kind.is_dir() {
                if entry.file_name() == ".git" {
                    continue;
                }
                walk(root, &path, out, bytes)?;
            } else {
                *bytes += entry.metadata().ok()?.len();
                if out.len() >= MAX_FILES || *bytes > MAX_BYTES {
                    return None;
                }
                let rel = path.strip_prefix(root).ok()?.to_string_lossy().into_owned();
                out.push((rel, path));
            }
        }
        Some(())
    }
    let mut files = Vec::new();
    let mut bytes = 0;
    walk(dir, dir, &mut files, &mut bytes).ok_or("its files cannot be read here")?;
    files.sort();
    let mut hasher = Sha256::new();
    let mut kept = BTreeMap::new();
    for (rel, path) in &files {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        let link = std::fs::symlink_metadata(path).map_err(|e| format!("{rel}: {e}"))?;
        if link.file_type().is_symlink() {
            hasher.update(b"link:");
            let target = std::fs::read_link(path).map_err(|e| format!("{rel}: {e}"))?;
            hasher.update(target.to_string_lossy().as_bytes());
        } else {
            let content = std::fs::read(path).map_err(|e| format!("{rel}: {e}"))?;
            hasher.update(&content);
            if let Ok(text) = String::from_utf8(content) {
                kept.insert(rel.clone(), text);
            }
        }
        hasher.update([0]);
    }
    let found: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if found != expected {
        return Err("its files changed since the daemon hashed them".to_string());
    }
    Ok(kept)
}

/// The runtime components and bundled plugins of `table` that have a UI
/// half, dependencies first.
fn bundled_ui_plugins(table: Bundle) -> Vec<UiPlugin> {
    let mut found: Vec<(&str, &str)> = table
        .iter()
        .filter_map(|(path, _)| {
            let (dir, rest) = path.split_once('/')?;
            Some((dir, rest.split_once('/')?.0))
        })
        .filter(|(dir, _)| matches!(*dir, "runtime" | "plugins"))
        .collect();
    found.sort_unstable();
    found.dedup();
    let origin_of = |name: &str| -> PluginOrigin {
        if found.contains(&("runtime", name)) {
            PluginOrigin::Runtime
        } else {
            PluginOrigin::Bundled
        }
    };
    let mut names: Vec<&str> = found.iter().map(|(_, name)| *name).collect();
    names.sort_unstable();
    names.dedup();
    let manifest = |name: &str| -> Json {
        let key = format!(
            "{}plugin.json",
            rb_lua::plugins::bundle_prefix(&origin_of(name), name)
        );
        table
            .iter()
            .find(|(path, _)| *path == key)
            .and_then(|(_, text)| serde_json::from_str(text).ok())
            .unwrap_or(Json::Null)
    };
    let before = |name: &str| -> Vec<String> {
        let manifest = manifest(name);
        ["depends", "optional_depends"]
            .iter()
            .filter_map(|key| manifest.get(key).and_then(Json::as_object))
            .flat_map(|map| map.keys().cloned())
            .collect()
    };
    let mut ordered: Vec<String> = Vec::new();
    let mut waiting: Vec<&str> = names.clone();
    while !waiting.is_empty() {
        let next = waiting
            .iter()
            .position(|name| {
                before(name)
                    .iter()
                    .all(|dep| ordered.contains(dep) || !names.contains(&dep.as_str()))
            })
            // A cycle: take the first and go on, as no plugin can wait here.
            .unwrap_or(0);
        ordered.push(waiting.remove(next).to_string());
    }
    ordered
        .into_iter()
        .filter_map(|name| {
            let origin = origin_of(&name);
            let root =
                PluginRoot::embedded_under(table, rb_lua::plugins::bundle_prefix(&origin, &name));
            if !root
                .list("ui")
                .iter()
                .chain(root.list("after/ui").iter())
                .any(|file| file.ends_with(".lua"))
            {
                return None;
            }
            let manifest = manifest(&name);
            let version = manifest
                .get("version")
                .and_then(Json::as_str)
                .unwrap_or("0.0.0");
            let info: PluginInfo = serde_json::from_value(serde_json::json!({
                "name": name,
                "version": version,
                "origin": origin,
                "root": format!("{}:{name}", origin.word()),
                "enabled": true,
                "halves": { "ui": true },
                "depends": manifest.get("depends").cloned().unwrap_or_else(|| serde_json::json!({})),
                "opts": match rb_lua::config_runtime::component(&name) {
                    Some(component) => {
                        Json::Object(rb_lua::config_runtime::default_options(component))
                    }
                    None => defaults_of(&manifest),
                },
            }))
            .ok()?;
            Some(UiPlugin { info, root })
        })
        .collect()
}

/// The options a manifest gives a default, as the daemon would report them
/// with no config layer.
fn defaults_of(manifest: &Json) -> Json {
    let mut out = Map::new();
    if let Some(config) = manifest.get("config").and_then(Json::as_object) {
        for (key, spec) in config {
            if let Some(default) = spec.get("default").filter(|d| !d.is_null()) {
                out.insert(key.clone(), default.clone());
            }
        }
    }
    Json::Object(out)
}

/// The `.lua` files of `dir` in a plugin, in byte order.
fn scripts(root: &PluginRoot, dir: &str) -> Vec<String> {
    root.list(dir)
        .into_iter()
        .filter(|name| name.ends_with(".lua"))
        .map(|name| format!("{dir}/{name}"))
        .filter(|rel| root.is_file(rel))
        .collect()
}

/// Whose word the plugin set is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SetAuthority {
    /// The daemon reported the set. Its enabled plugins and their options
    /// stand. What this VM works out from the spec is checked against it, and
    /// a difference is a diagnostic.
    Daemon,
    /// No daemon (the preview, a headless run, a spec): the spec this VM
    /// evaluates decides which of the plugins load, and with what options.
    #[default]
    Local,
}

/// What a UI VM is built from besides the plugins it runs.
#[derive(Clone, Debug, Default)]
pub struct UiBuild {
    /// Every plugin of the set the daemon reported, with or without a UI
    /// half: the ones whose `keys` this VM binds. Empty means the plugins
    /// the VM runs.
    pub infos: Vec<PluginInfo>,
    /// The trusted project of the session on show: its `.rustbucket/init.lua` and
    /// `.rustbucket/init.local.lua` run after the user's file.
    pub project: Option<ProjectConfig>,
    pub authority: SetAuthority,
}

impl UiBuild {
    /// What decides whether two builds make the same UI: the plugins, the
    /// keys of the set, and the project's files. A UI is kept when the key of
    /// the build it came from equals the key of the build a session asks for.
    pub fn key(&self, plugins: &[UiPlugin]) -> Json {
        let keys: Vec<Json> = self
            .infos
            .iter()
            .filter(|info| info.enabled)
            .map(|info| serde_json::json!([info.name, info.keys, info.spec_keys]))
            .collect();
        serde_json::json!({
            "plugins": plugin_set_key(plugins),
            "keys": keys,
            "project": self.project,
        })
    }
}

/// What to load.
pub struct UiLoadPlan<'a> {
    /// The plugins this VM runs, with a UI half, in the order the daemon gave.
    pub plugins: &'a [UiPlugin],
    pub config_dir: &'a Path,
    pub build: &'a UiBuild,
}

impl<'a> UiLoadPlan<'a> {
    /// A plan with no daemon behind it and no project: the spec this VM
    /// evaluates decides which plugins load.
    pub fn local(plugins: &'a [UiPlugin], config_dir: &'a Path) -> Self {
        static LOCAL: UiBuild = UiBuild {
            infos: Vec::new(),
            project: None,
            authority: SetAuthority::Local,
        };
        Self {
            plugins,
            config_dir,
            build: &LOCAL,
        }
    }
}

/// A VM built from a set of plugins and the user's and the project's files.
pub struct UiLoaded {
    pub host: UiLuaHost,
    /// The plugins the VM was built from: fewer than the plan's when the
    /// spec turned one off, with the options setup saw.
    pub plugins: Vec<UiPlugin>,
    pub problems: Vec<UiLoadProblem>,
    /// The files the VM was built from, as they were when it began to load,
    /// for telling when they change.
    pub stamp: super::ConfigStamp,
}

/// Build the UI VM. The user's file, then the project's, run first, in the
/// VM itself. An error in either is a problem in the result, with the file,
/// line and traceback: the file stops where it failed and the rest loads, as
/// in Neovim. A plugin that fails costs only itself. Only a VM that cannot be
/// made fails the build.
pub fn load(plan: &UiLoadPlan<'_>) -> Result<UiLoaded> {
    build(plan, false)
}

pub(crate) fn load_read_only(plan: &UiLoadPlan<'_>) -> Result<UiLoaded> {
    build(plan, true)
}

fn problem(
    plugin: Option<&str>,
    file: Option<&str>,
    message: String,
    error: bool,
) -> UiLoadProblem {
    UiLoadProblem {
        plugin: plugin.map(str::to_string),
        file: file.map(str::to_string),
        message,
        error,
    }
}

/// A failure of a config file or of what it asked for.
fn config_problem(file: Option<&str>, message: String) -> UiLoadProblem {
    problem(None, file, message, true)
}

/// The layer whose file is running, as the loader keeps it.
#[derive(Clone, Copy)]
struct Layer {
    spec: SpecLayer,
    owner: FileOwner,
}

impl Layer {
    const USER: Layer = Layer {
        spec: SpecLayer::User,
        owner: FileOwner::User,
    };
    const PROJECT: Layer = Layer {
        spec: SpecLayer::Project,
        owner: FileOwner::Project,
    };
    const LOCAL: Layer = Layer {
        spec: SpecLayer::ProjectLocal,
        owner: FileOwner::Project,
    };

    fn of(spec: SpecLayer) -> Layer {
        match spec {
            SpecLayer::User => Self::USER,
            SpecLayer::Project => Self::PROJECT,
            SpecLayer::ProjectLocal => Self::LOCAL,
        }
    }
}

/// Who the user's and the project's files run as.
#[derive(Clone, Copy)]
enum FileOwner {
    User,
    Project,
}

impl FileOwner {
    fn lua(self) -> LuaOwner {
        match self {
            Self::User => LuaOwner::User,
            Self::Project => LuaOwner::Project,
        }
    }
}

/// Run `f` as the owner of `layer`, with that layer's rank for what it
/// registers and the load budget.
fn as_layer<R>(
    host: &UiLuaHost,
    layer: Layer,
    label: &str,
    f: impl FnOnce() -> mlua::Result<R>,
) -> mlua::Result<R> {
    let _window = host.vm.open_registration(layer.owner.lua());
    host.registries
        .plugin_roots
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .set_project_local(matches!(layer.spec, SpecLayer::ProjectLocal));
    let outcome = host.vm.call_as(
        rb_lua::Root::new(layer.owner.lua(), label),
        host.vm.budgets().load,
        "script budget exceeded",
        f,
    );
    host.registries
        .plugin_roots
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .set_project_local(false);
    outcome
}

/// Run one init file as its layer. An error is a problem, and the layer's
/// registrations up to the error stay.
fn run_init(
    host: &UiLuaHost,
    layer: Layer,
    declares: bool,
    name: &str,
    source: &str,
    problems: &mut Vec<UiLoadProblem>,
) {
    let spec = SpecApi::of(&host.lua);
    // Only the first file of a layer declares the spec. An `after` file runs
    // when the set is settled.
    spec.set_layer(declares.then_some(layer.spec));
    // The chunk is named for its owner, so a function the file defines is
    // the user's or the project's when a render or a callback calls it.
    let chunk = match layer.owner {
        FileOwner::User => rb_lua::attribution::chunk::user(name),
        FileOwner::Project => rb_lua::attribution::chunk::project(name),
    };
    let outcome = as_layer(host, layer, name, || {
        host.lua.load(source).set_name(format!("@{chunk}")).exec()
    });
    spec.set_layer(None);
    host.log_patches(matches!(layer.spec, SpecLayer::ProjectLocal));
    if let Err(error) = outcome {
        problems.push(config_problem(Some(name), format!("{name}: {error}")));
    }
}

/// The module roots with the project's `.rustbucket/` above the user's directory.
/// Its files are the bytes the daemon trusted, never the disk.
fn project_root(project: &ProjectConfig) -> ModuleRoot {
    let root = PathBuf::from(&project.root);
    let approved: rb_lua::runtime_path::ApprovedSources = std::sync::Arc::new(
        project
            .files
            .iter()
            .map(|(path, source)| (PathBuf::from(path), source.clone().into_bytes()))
            .collect(),
    );
    ModuleRoot {
        root: PluginRoot::Config(root.join(".rustbucket")),
        approved: Some(approved),
        origin: "project".to_string(),
        plugin: None,
    }
}

/// The project as it may run: all of it with trust, none of it without. The
/// daemon sends nothing from an untrusted project; a file that arrives anyway
/// does not run and cannot be required.
fn only_what_may_run(project: &ProjectConfig) -> ProjectConfig {
    if project.trusted {
        return project.clone();
    }
    ProjectConfig {
        root: project.root.clone(),
        trusted: false,
        files: Default::default(),
    }
}

fn project_file<'a>(project: &'a ProjectConfig, rel: &str) -> Option<&'a str> {
    let path = PathBuf::from(&project.root).join(rel);
    project
        .files
        .get(path.to_string_lossy().as_ref())
        .map(String::as_str)
}

/// What a plugin's `config` function and the spec's functions are handed as
/// `plugin`.
struct PluginHandle {
    table: Table,
}

fn plugin_handle(
    lua: &Lua,
    plugin: &UiPlugin,
    opts: &Map<String, Json>,
) -> mlua::Result<PluginHandle> {
    let table = lua.create_table()?;
    table.set("name", plugin.name())?;
    table.set("version", plugin.info.version.as_str())?;
    table.set("origin", plugin.info.origin.word())?;
    match &plugin.root {
        PluginRoot::Dir(dir) | PluginRoot::Config(dir) => {
            table.set("dir", dir.to_string_lossy().as_ref())?;
        }
        PluginRoot::Embedded { .. } => table.set("dir", format!("bundled:{}", plugin.name()))?,
        PluginRoot::Owned(_) => table.set("dir", plugin.info.root.as_str())?,
    }
    table.set(
        "opts",
        rb_lua::json::to_lua_plain(lua, &Json::Object(opts.clone()))?,
    )?;
    // `plugin.setup(opts)` runs the plugin's own setup function.
    table.set(
        "setup",
        PluginApi::of(lua).setup_caller(lua, plugin.name())?,
    )?;
    Ok(PluginHandle { table })
}

fn build(plan: &UiLoadPlan<'_>, read_only: bool) -> Result<UiLoaded> {
    // Before any file is read, so an edit made while the VM builds is seen as
    // a change.
    let stamp =
        super::ConfigStamp::take(plan.config_dir, plan.build.project.as_ref(), plan.plugins);
    let host = UiLuaHost::new()?;
    // `rb.ui.config_dir` answers where the user's `init.lua` lives, so a
    // command can open it (`/config`) without re-solving the directories.
    let _ = host
        .registries
        .config_dir
        .set(plan.config_dir.to_path_buf());
    if read_only {
        // Clipboard copy is synchronous, unlike queued runtime effects. Block
        // it before any config or plugin code gets a chance to call it.
        *host
            .registries
            .clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = ClipboardCopy(std::sync::Arc::new(|_| false));
    }
    let lua = &host.lua;
    let api = PluginApi::of(lua);
    let mut problems: Vec<UiLoadProblem> = Vec::new();

    // Where `require` looks. A module in the user's config directory ranks
    // above a plugin's of the same name. The project's `.rustbucket/` joins above
    // both once the user's `init.lua` has run, so the user's own file never
    // meets a project module of the same name. From then on it stays on top,
    // through plugin load and at runtime, but for the user's `after/init.lua`.
    // A project module can therefore shadow a plugin's or the user's of the
    // same name, the way Neovim puts the config directory first on the
    // runtime path.
    let modules: Vec<PluginModules> = plan
        .plugins
        .iter()
        .map(|p| PluginModules {
            name: p.name().to_string(),
            rank: p.rank(),
            root: p.root.clone(),
        })
        .collect();
    let base_roots = rb_lua::plugins::module_roots(
        vec![(PluginRoot::Config(plan.config_dir.to_path_buf()), "user")],
        &modules,
    );
    rb_lua::runtime_path::set_module_roots(lua, base_roots.clone()).map_err(lua_err)?;
    api.set_plugins(known(plan.plugins.iter().filter(|p| p.info.enabled)));
    {
        let mut kinds = host
            .registries
            .plugin_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for info in &plan.build.infos {
            kinds.insert(info.name.clone(), root_kind_of(&info.origin));
        }
        for plugin in plan.plugins {
            kinds.insert(plugin.name().to_string(), plugin.root_kind());
        }
    }

    // The ui modules were `ui.*` once. A directory of overrides under the old
    // name replaces nothing now.
    let old_ui = plan.config_dir.join("lua").join("ui");
    if old_ui.is_dir() {
        problems.push(problem(
            None,
            Some(&old_ui.to_string_lossy()),
            format!(
                "{}: the ui modules moved to rb.ui: move these files to {}",
                old_ui.display(),
                plan.config_dir.join("lua").join("rb").join("ui").display()
            ),
            false,
        ));
    }
    // A plugin found outside the runtime that is named like a component
    // replaces it, and a spec may name it.
    // A runtime copy in the set won: a plugin of its name whose manifest did
    // not read replaces nothing.
    let infos = || {
        plan.plugins
            .iter()
            .map(|p| &p.info)
            .chain(&plan.build.infos)
    };
    SpecApi::of(lua).add_found(
        infos()
            .filter(|info| !info.origin.is_runtime())
            .filter(|info| {
                !infos().any(|other| other.origin.is_runtime() && other.name == info.name)
            })
            .map(|info| info.name.clone()),
    );
    // The user's file, then the project's, before any plugin.
    host.registries.deferred.set_open(true);
    let init = plan.config_dir.join("init.lua");
    match std::fs::read_to_string(&init) {
        Ok(source) => run_init(
            &host,
            Layer::USER,
            true,
            &init.to_string_lossy(),
            &source,
            &mut problems,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => problems.push(config_problem(
            Some(&init.to_string_lossy()),
            format!("{}: {e}", init.display()),
        )),
    }
    // The values the UI saved, over the user's file and under the project's.
    // The daemon says when one hides a value of `init.lua`.
    match rb_lua::settings::read(plan.config_dir) {
        Ok(file) => {
            let path = rb_lua::settings::path(plan.config_dir);
            let mut applied = rb_lua::settings::apply(&host.options, &file);
            if let Err(error) = rb_lua::settings::apply_plugins(lua, &file) {
                applied.errors.push(error.to_string());
            }
            for message in applied.errors {
                problems.push(config_problem(
                    Some(&path.to_string_lossy()),
                    format!("{}: {message}", path.display()),
                ));
            }
        }
        Err(message) => problems.push(config_problem(
            Some(&rb_lua::settings::path(plan.config_dir).to_string_lossy()),
            message,
        )),
    }
    // Without trust only the owner's untracked local file is the project's:
    // the daemon sends no other, and no other can be required here either.
    let project = plan.build.project.as_ref().map(only_what_may_run);
    if let Some(project) = &project {
        let mut roots = base_roots.clone();
        roots.insert(0, project_root(project));
        rb_lua::runtime_path::set_module_roots(lua, roots).map_err(lua_err)?;
        let base = PathBuf::from(&project.root);
        for (rel, layer) in [
            (".rustbucket/init.lua", Layer::PROJECT),
            (".rustbucket/init.local.lua", Layer::LOCAL),
        ] {
            if let Some(source) = project_file(project, rel) {
                run_init(
                    &host,
                    layer,
                    true,
                    &base.join(rel).to_string_lossy(),
                    source,
                    &mut problems,
                );
            }
        }
    }
    host.registries.deferred.set_open(false);
    for left_out in SpecApi::of(lua).take_problems() {
        problems.push(config_problem(
            Some(&left_out.source),
            format!("rb.plugins.setup: {}", left_out.message),
        ));
    }

    // Resolve. The spec the files wrote is read once; the daemon's set stands.
    let specs: BTreeMap<String, PluginSpec> = SpecApi::of(lua)
        .merged()
        .into_iter()
        .map(|spec| (spec.name.clone(), spec))
        .collect();
    // Plugins a spec function failed for (`enabled`, `cond`, `opts`, `init`,
    // `config`) do not load: the failure costs that plugin alone.
    let mut failed: BTreeSet<String> = BTreeSet::new();
    let mut resolved = resolve_set(&host, plan, &specs, &mut problems, &mut failed);
    // From here the known plugins are the ones that load, a ui kept for want
    // of a layout among them.
    api.set_plugins(known(resolved.plugins.iter().map(|m| &m.plugin)));

    // Opts are final before any plugin code runs, then every `init`.
    for plugin in &resolved.plugins {
        api.set_opts(plugin.name(), plugin.opts.clone());
    }
    for plugin in &resolved.plugins {
        let Some(spec) = specs.get(plugin.name()) else {
            continue;
        };
        let Some((init_layer, init)) = &spec.init else {
            continue;
        };
        let handle = &resolved.handles[plugin.name()];
        // As the file that wrote it.
        let layer = Layer::of(*init_layer);
        let outcome = as_layer(&host, layer, &format!("{} init", plugin.name()), || {
            init.call::<()>(handle.table.clone())
        });
        if let Err(error) = outcome {
            failed.insert(plugin.name().to_string());
            problems.push(problem(
                Some(plugin.name()),
                None,
                format!("init: {error}"),
                true,
            ));
        }
    }

    // Each plugin in dependency order: its files, its `config`, its keys,
    // then its `after/`.
    for plugin in &resolved.plugins {
        let name = plugin.name();
        run_dir(
            &host,
            std::slice::from_ref(&plugin.plugin),
            "ui",
            &mut failed,
            &mut problems,
        );
        if !failed.contains(name) {
            run_config(
                &host,
                plugin,
                specs.get(name),
                &resolved.handles[name],
                &mut failed,
                &mut problems,
            );
        }
    }
    // The ui component turned off with no plugin to lay the screen out
    // would leave it blank: it loads after all, and says why.
    if let Some(member) = ui_fallback(&host, plan, &resolved) {
        match plugin_handle(lua, &member.plugin, &member.opts) {
            Ok(handle) => {
                problems.push(problem(
                    Some(member.name()),
                    None,
                    UI_KEPT.to_string(),
                    true,
                ));
                api.set_plugins(known(
                    resolved
                        .plugins
                        .iter()
                        .map(|m| &m.plugin)
                        .chain(std::iter::once(&member.plugin)),
                ));
                api.set_opts(member.name(), member.opts.clone());
                run_dir(
                    &host,
                    std::slice::from_ref(&member.plugin),
                    "ui",
                    &mut failed,
                    &mut problems,
                );
                if !failed.contains(member.name()) {
                    run_config(&host, &member, None, &handle, &mut failed, &mut problems);
                }
                resolved.handles.insert(member.name().to_string(), handle);
                resolved.plugins.push(member);
            }
            Err(error) => problems.push(problem(Some("ui"), None, format!("{error}"), true)),
        }
    }
    // What the init files set and deferred is applied now that the plugins
    // have loaded, before any `after` file runs.
    host.log_patches(false);
    apply_options_and_deferred(&host, &mut problems);

    // Now the `after` files, the plugins' first.
    for plugin in &resolved.plugins {
        run_dir(
            &host,
            std::slice::from_ref(&plugin.plugin),
            "after/ui",
            &mut failed,
            &mut problems,
        );
    }
    bind_keys(&host, plan, &resolved, &specs, &failed, &mut problems);

    // The user's `after/init.lua`, then the project's, each as its own layer
    // and with the calls that name a plugin's registrations still waiting.
    // The user's file runs over the base roots; the project's roots go back on
    // top for its file and stay there at runtime.
    host.registries.deferred.set_open(true);
    rb_lua::runtime_path::set_module_roots(lua, base_roots.clone()).map_err(lua_err)?;
    let after = plan.config_dir.join("after/init.lua");
    match std::fs::read_to_string(&after) {
        Ok(source) => run_init(
            &host,
            Layer::USER,
            false,
            &after.to_string_lossy(),
            &source,
            &mut problems,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => problems.push(config_problem(
            Some(&after.to_string_lossy()),
            format!("{}: {e}", after.display()),
        )),
    }
    if let Some(project) = &project {
        let mut roots = base_roots.clone();
        roots.insert(0, project_root(project));
        rb_lua::runtime_path::set_module_roots(lua, roots).map_err(lua_err)?;
        if let Some(source) = project_file(project, ".rustbucket/after/init.lua") {
            run_init(
                &host,
                Layer::PROJECT,
                false,
                &PathBuf::from(&project.root)
                    .join(".rustbucket/after/init.lua")
                    .to_string_lossy(),
                source,
                &mut problems,
            );
        }
    }
    host.registries.deferred.set_open(false);
    apply_options_and_deferred(&host, &mut problems);
    host.options.set_open(false);
    // The themes are all registered now: judge the words the user's files
    // gave their own highlight groups. The group stays set and draws what it
    // can; the load goes on.
    for (group, field, word) in host.registries.themes.lock().unwrap().unknown_user_words() {
        problems.push(config_problem(
            None,
            format!(
                "rb.ui.hl.set: {group}: {field}: unknown color '{word}' \
                 (not a palette key of any theme or a color name)"
            ),
        ));
    }
    for left_out in host.repair_registries() {
        problems.push(problem(None, None, left_out, true));
    }

    // The freeze: every file has had its say, so claimants are settled and the
    // checks that need the whole picture run once, here.
    problems.extend(host.freeze());
    host.registries
        .loaded
        .store(true, std::sync::atomic::Ordering::SeqCst);

    // The plugins now report the options setup saw.
    let mut kept: Vec<UiPlugin> = resolved.plugins.into_iter().map(|p| p.plugin).collect();
    for plugin in &mut kept {
        if let Some(opts) = api.opts_with_fns(plugin.name()) {
            let (public, fn_opts) =
                rb_lua::plugin_options::public_split(&std::collections::BTreeMap::new(), &opts);
            plugin.info.opts = Json::Object(public);
            plugin.info.fn_opts = fn_opts;
        }
    }
    Ok(UiLoaded {
        host,
        plugins: kept,
        problems,
        stamp,
    })
}

/// Why the ui component loads though `rb.opt.ui.enabled` is false.
const UI_KEPT: &str = "rb.opt.ui.enabled is false and no plugin registers a layout, so the \
                       runtime's ui stays loaded. Turning it off needs a replacement UI plugin \
                       that registers one";

/// The known plugins `rb.plugin` answers for.
fn known<'a>(plugins: impl Iterator<Item = &'a UiPlugin>) -> Vec<KnownPlugin> {
    plugins
        .map(|p| KnownPlugin {
            name: p.name().to_string(),
            info: serde_json::to_value(&p.info).unwrap_or_default(),
            root: p.root.clone(),
            opts: p.info.opts.as_object().cloned().unwrap_or_default(),
        })
        .collect()
}

/// Whether the set holds a plugin from outside the runtime that may lay the
/// screen out in the ui component's place: one with a UI half that declares
/// panels of its own. A plugin with none has nothing to lay out without the
/// ui component's panels. One named `ui` replaces the component and is
/// judged on its own: it is on or off as `rb.opt.ui.enabled` says.
fn other_ui(plan: &UiLoadPlan<'_>) -> bool {
    plan.plugins.iter().any(|p| {
        p.info.enabled
            && p.info.halves.ui
            && !p.info.origin.is_runtime()
            && p.info.origin != PluginOrigin::Bundled
            && p.name() != "ui"
            && !p.info.panels.is_empty()
    })
}

/// Whether a plugin of the user's, the project's or the session's named `ui`
/// is on: it is the UI, and the runtime's copy stands by.
fn replacement_ui_on(plan: &UiLoadPlan<'_>, on: bool) -> bool {
    plan.plugins.iter().any(|p| {
        p.name() == "ui"
            && !p.info.origin.is_runtime()
            && match plan.build.authority {
                SetAuthority::Local => on,
                SetAuthority::Daemon => p.info.enabled,
            }
    })
}

/// The runtime's ui, when it is off, another UI plugin loaded in its place,
/// and nothing registered a layout.
fn ui_fallback(host: &UiLuaHost, plan: &UiLoadPlan<'_>, resolved: &Resolved) -> Option<Member> {
    if resolved.plugins.iter().any(|m| m.name() == "ui") {
        return None;
    }
    let plugin = plan
        .plugins
        .iter()
        .find(|p| p.name() == "ui" && p.info.origin.is_runtime())?;
    let any_layout = host
        .registries
        .layouts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries()
        .next()
        .is_some();
    if any_layout {
        return None;
    }
    let component = rb_lua::config_runtime::component("ui")?;
    let opts = match plan.build.authority {
        SetAuthority::Local => {
            rb_lua::config_runtime::options_of(component, &host.options.effective()).1
        }
        SetAuthority::Daemon => plugin.info.opts.as_object().cloned().unwrap_or_default(),
    };
    Some(Member {
        plugin: loaded(plugin),
        opts,
    })
}

/// `plugin` as one that loads: a runtime ui kept for want of a layout is on.
fn loaded(plugin: &UiPlugin) -> UiPlugin {
    let mut plugin = plugin.clone();
    plugin.info.enabled = true;
    plugin.info.disabled_reason = None;
    plugin
}

/// Apply the `rb.opt.ui` patches written so far, then run the calls the files
/// deferred, each as the file that made it.
fn apply_options_and_deferred(host: &UiLuaHost, problems: &mut Vec<UiLoadProblem>) {
    if let Err(error) = host.apply_ui_options(problems) {
        problems.push(config_problem(None, format!("rb.opt.ui: {error:#}")));
    }
    for replay in host.registries.deferred.replay(&host.vm, &host.registries) {
        problems.push(config_problem(
            Some(&replay.file),
            format!("{}: {}: {}", replay.file, replay.name, replay.error),
        ));
    }
}

/// A plugin of the set with the options it runs with.
struct Member {
    plugin: UiPlugin,
    opts: Map<String, Json>,
}

impl Member {
    fn name(&self) -> &str {
        self.plugin.name()
    }
}

struct Resolved {
    plugins: Vec<Member>,
    handles: BTreeMap<String, PluginHandle>,
}

fn option_problems(
    plugin: &str,
    found: Vec<rb_lua::plugin_options::OptionProblem>,
    problems: &mut Vec<UiLoadProblem>,
) {
    for found in found {
        problems.push(problem(Some(plugin), None, found.message, found.error));
    }
}

/// Settle which plugins load and with which options, from the spec the files
/// wrote and the set the plan carries.
fn resolve_set(
    host: &UiLuaHost,
    plan: &UiLoadPlan<'_>,
    specs: &BTreeMap<String, PluginSpec>,
    problems: &mut Vec<UiLoadProblem>,
    failed: &mut BTreeSet<String>,
) -> Resolved {
    let lua = &host.lua;
    let mut members = Vec::new();
    let mut handles = BTreeMap::new();
    let mut turned_off: BTreeSet<String> = BTreeSet::new();
    let effective = host.options.effective();
    for plugin in plan.plugins {
        let name = plugin.name();
        // What needs a plugin this VM left out cannot load.
        let after_off = |turned_off: &BTreeSet<String>| {
            plugin
                .info
                .depends
                .keys()
                .find(|d| turned_off.contains(*d))
                .cloned()
        };
        // A component of the runtime: no spec names it, `rb.opt.<name>`
        // holds its options and whether it loads. The daemon's word stands
        // when there is one.
        if let Some(component) = rb_lua::config_runtime::component(name) {
            let (on, local) = rb_lua::config_runtime::options_of(component, &effective);
            let runtime = plugin.info.origin.is_runtime();
            let off = match plan.build.authority {
                SetAuthority::Local => {
                    !on || !plugin.info.enabled || after_off(&turned_off).is_some()
                }
                SetAuthority::Daemon => !plugin.info.enabled,
            };
            // A replacement `ui` that is on is the UI: the runtime's copy
            // stands by, off, with no word.
            let standby = runtime && name == "ui" && replacement_ui_on(plan, on);
            if off || standby {
                turned_off.insert(name.to_string());
                // The ui off, the runtime's or a replacement's, with no other
                // UI plugin would leave the screen blank: the runtime's stays,
                // where it loads, and says why. What needs it stays off, as
                // the daemon has it.
                let keep = name == "ui" && runtime && !standby && !other_ui(plan);
                if !keep {
                    continue;
                }
                problems.push(problem(Some(name), None, UI_KEPT.to_string(), true));
            }
            let opts = match plan.build.authority {
                SetAuthority::Local => local,
                SetAuthority::Daemon => daemon_component_opts(component, plugin, local, problems),
            };
            match plugin_handle(lua, plugin, &opts) {
                Ok(handle) => {
                    handles.insert(name.to_string(), handle);
                    members.push(Member {
                        plugin: loaded(plugin),
                        opts,
                    });
                }
                Err(error) => problems.push(problem(Some(name), None, format!("{error}"), true)),
            }
            continue;
        }
        // A plugin the binary embeds loads, as any other, when a spec names
        // it. With a daemon, its set says so.
        if plan.build.authority == SetAuthority::Local
            && plugin.info.origin == PluginOrigin::Bundled
            && !specs.contains_key(name)
        {
            turned_off.insert(name.to_string());
            continue;
        }
        let schema = rb_lua::plugin_options::manifest_specs(&plugin.root).unwrap_or_default();
        let daemon_opts = plugin.info.opts.as_object().cloned().unwrap_or_default();
        // The options the set reports before any spec: the manifest
        // defaults. The spec of the files goes on top.
        let base = match &plugin.info.base_opts {
            Json::Object(base) => base.clone(),
            // A set with no pre-spec options (a spec run, an older daemon).
            _ => daemon_opts.clone(),
        };
        let handle = match plugin_handle(lua, plugin, &base) {
            Ok(handle) => handle,
            Err(error) => {
                problems.push(problem(Some(name), None, format!("{error}"), true));
                continue;
            }
        };
        let mut opts = base.clone();
        let mut off: Option<&'static str> = None;
        if let Some(spec) = specs.get(name) {
            // Each function runs as the layer of the fragment that wrote it:
            // its owner, its registration window and its project-local flag.
            let run = |layer: SpecLayer,
                       label: &str,
                       call: &mut dyn FnMut() -> mlua::Result<mlua::Value>| {
                as_layer(host, Layer::of(layer), label, call)
            };
            match spec.enabled_with(lua, &handle.table, &run) {
                Ok((true, _)) => {}
                Ok((false, field)) => off = Some(field.unwrap_or("enabled")),
                Err(error) => {
                    failed.insert(name.to_string());
                    problems.push(problem(Some(name), None, format!("enabled: {error}"), true))
                }
            }
            let mut found = Vec::new();
            match spec.final_opts_with(lua, &handle.table, &schema, base.clone(), &mut found, &run)
            {
                Ok(map) => opts = map,
                Err(error) => {
                    failed.insert(name.to_string());
                    problems.push(problem(Some(name), None, format!("opts: {error}"), true))
                }
            }
            option_problems(name, found, problems);
        }
        match plan.build.authority {
            SetAuthority::Local => {
                if off.is_some() {
                    turned_off.insert(name.to_string());
                    continue;
                }
                // What needs a plugin the spec turned off cannot load.
                if let Some(dep) = plugin.info.depends.keys().find(|d| turned_off.contains(*d)) {
                    problems.push(problem(
                        Some(name),
                        None,
                        format!("plugin {name} is not loaded: it depends on {dep}, which is off"),
                        false,
                    ));
                    turned_off.insert(name.to_string());
                    continue;
                }
            }
            SetAuthority::Daemon => {
                if let Some(field) = off {
                    problems.push(problem(
                        Some(name),
                        None,
                        format!(
                            "the spec turns plugin {name} off ({field}) and the daemon loaded it. \
                             The daemon's set stands, so the UI loads it too"
                        ),
                        false,
                    ));
                }
                // The daemon's options stand. Where the two agree, keep the
                // fuller map: the daemon leaves out sensitive keys. A
                // function lives in the VM that ran the spec, so the
                // comparison is of the data, and the daemon's data keeps
                // this VM's functions.
                let mine = rb_lua::plugin_options::public_of(&schema, &opts);
                if mine != daemon_opts {
                    problems.push(problem(
                        Some(name),
                        None,
                        format!(
                            "the options of plugin {name} differ between the daemon and the \
                             UI. The daemon reports {}, this VM worked out {}. The daemon's \
                             stand. A spec that reads something only one VM has (a function \
                             in `opts` or `enabled`) does this",
                            Json::Object(daemon_opts.clone()),
                            Json::Object(mine),
                        ),
                        false,
                    ));
                    let mut stand = daemon_opts;
                    rb_lua::plugin_options::graft_fns(&mut stand, &opts);
                    opts = stand;
                }
            }
        }
        // `plugin.opts` in `config` and `init` are the final options.
        if let Ok(final_opts) = rb_lua::opt_value::opts_to_lua(lua, &Json::Object(opts.clone())) {
            let _ = handle.table.set("opts", final_opts);
        }
        handles.insert(name.to_string(), handle);
        members.push(Member {
            plugin: plugin.clone(),
            opts,
        });
    }
    order_by_dependencies(&mut members, specs);
    Resolved {
        plugins: members,
        handles,
    }
}

/// The options of runtime component `plugin` under the daemon's set: the
/// daemon's, with this VM's own value of each option only the UI reads, where
/// this VM's files set one. An option both read that the two VMs worked out
/// differently is reported, and the daemon's stands.
fn daemon_component_opts(
    component: &rb_lua::config_runtime::Component,
    plugin: &UiPlugin,
    local: Map<String, Json>,
    problems: &mut Vec<UiLoadProblem>,
) -> Map<String, Json> {
    let mut opts = plugin.info.opts.as_object().cloned().unwrap_or_default();
    let mut differ = Map::new();
    let defaults = rb_lua::config_runtime::default_options(component);
    for (key, value) in local {
        if rb_lua::config_runtime::ui_only(component, &key) {
            if defaults.get(&key) != Some(&value) {
                opts.insert(key, value);
            }
        } else if plugin.info.origin.is_runtime() && opts.get(&key).is_some_and(|d| *d != value) {
            differ.insert(key, value);
        }
    }
    if !differ.is_empty() {
        let daemon: Map<String, Json> = differ
            .keys()
            .filter_map(|key| opts.get(key).map(|value| (key.clone(), value.clone())))
            .collect();
        problems.push(problem(
            Some(plugin.name()),
            None,
            format!(
                "the options of {} differ between the daemon and the UI. The daemon reports {}, \
                 this VM worked out {}. The daemon's stand. A file that sets rb.opt.{} in one VM \
                 only (under `rb.vm.kind`) does this",
                plugin.name(),
                Json::Object(daemon),
                Json::Object(differ),
                component.path,
            ),
            false,
        ));
    }
    opts
}

/// The spec's `dependencies` put a plugin after the ones it names, as the
/// manifests' `depends` already do. The order of the plugins stays otherwise.
fn order_by_dependencies(members: &mut Vec<Member>, specs: &BTreeMap<String, PluginSpec>) {
    let names: BTreeSet<String> = members.iter().map(|m| m.name().to_string()).collect();
    let wants = |member: &Member| -> Vec<String> {
        specs
            .get(member.name())
            .map(|spec| {
                spec.dependencies
                    .iter()
                    .filter(|dep| names.contains(*dep) && *dep != member.name())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut waiting: Vec<Member> = std::mem::take(members);
    let mut placed: BTreeSet<String> = BTreeSet::new();
    while !waiting.is_empty() {
        // A cycle: take the first and go on, as no plugin can wait here.
        let next = waiting
            .iter()
            .position(|m| wants(m).iter().all(|dep| placed.contains(dep)))
            .unwrap_or(0);
        let member = waiting.remove(next);
        placed.insert(member.name().to_string());
        members.push(member);
    }
}

/// A plugin's `config`: the spec's function for this VM, or the plugin's own
/// setup with the final options.
fn run_config(
    host: &UiLuaHost,
    member: &Member,
    spec: Option<&PluginSpec>,
    handle: &PluginHandle,
    failed: &mut BTreeSet<String>,
    problems: &mut Vec<UiLoadProblem>,
) {
    let name = member.name();
    let api = PluginApi::of(&host.lua);
    let budget = host.vm.budgets().load;
    let function = spec
        .and_then(|spec| spec.config.as_ref())
        .map(|(layer, config)| (*layer, config));
    if let Some((config_layer, function)) = function {
        // The spec's function replaces the default setup. It runs the plugin's
        // own with `plugin.setup(opts)`.
        let opts = match rb_lua::json::to_lua_plain(&host.lua, &Json::Object(member.opts.clone())) {
            Ok(opts) => opts,
            Err(error) => {
                failed.insert(name.to_string());
                problems.push(problem(Some(name), None, format!("config: {error}"), true));
                return;
            }
        };
        // As the file that wrote the `config`.
        let layer = Layer::of(config_layer);
        let outcome = as_layer(host, layer, &format!("{name} config"), || {
            function.call::<()>((handle.table.clone(), opts))
        });
        if let Err(error) = outcome {
            failed.insert(name.to_string());
            problems.push(problem(Some(name), None, format!("config: {error}"), true));
        }
        return;
    }
    if let Err(error) = api.run_setup(&host.vm, name, budget) {
        failed.insert(name.to_string());
        problems.push(problem(Some(name), None, format!("setup: {error}"), true));
    }
}

fn plugin_key_text(keys: &[PluginKey]) -> Vec<String> {
    let mut out: Vec<String> = keys
        .iter()
        .map(|k| {
            format!(
                "{} {} {} {} {:?}",
                k.mode,
                k.key,
                k.action,
                k.layer.as_deref().unwrap_or(""),
                k.context
            )
        })
        .collect();
    out.sort();
    out
}

/// Bind the keys: each plugin's manifest `keys` at the plugin's rank, unless
/// its spec gave its own list (or `keys = false`), and the spec's `keys` at
/// the rank of the layer that wrote them.
fn bind_keys(
    host: &UiLuaHost,
    plan: &UiLoadPlan<'_>,
    resolved: &Resolved,
    specs: &BTreeMap<String, PluginSpec>,
    failed: &BTreeSet<String>,
    problems: &mut Vec<UiLoadProblem>,
) {
    let lua = &host.lua;
    let keyed: Vec<&PluginInfo> = if plan.build.infos.is_empty() {
        resolved.plugins.iter().map(|m| &m.plugin.info).collect()
    } else {
        let loaded: BTreeSet<&str> = resolved.plugins.iter().map(Member::name).collect();
        plan.build
            .infos
            .iter()
            .filter(|info| info.enabled)
            // A plugin with a UI half that this VM does not run (its files
            // are not here, it is turned off, an error stopped it) binds
            // nothing.
            .filter(|info| !info.halves.ui || loaded.contains(info.name.as_str()))
            .filter(|info| !failed.contains(&info.name))
            .collect()
    };
    let set: mlua::Result<Function> = (|| {
        let ui: Table = rb_lua::rb_table(lua)?.get("ui")?;
        let keymap: Table = ui.get("keymap")?;
        keymap.get("set")
    })();
    let register: mlua::Result<Function> = (|| {
        let ui: Table = rb_lua::rb_table(lua)?.get("ui")?;
        let action: Table = ui.get("action")?;
        action.get("register")
    })();
    let (Ok(set), Ok(register)) = (set, register) else {
        return;
    };
    for info in keyed {
        let name = info.name.as_str();
        let spec = specs.get(name);
        let own = spec.and_then(|spec| spec.keys.as_ref());
        if let Some(reported) = &info.spec_keys {
            let ours: Vec<PluginKey> = own
                .map(|keys| keys.iter().flat_map(|k| k.info()).collect())
                .unwrap_or_default();
            if own.is_some() && plugin_key_text(reported) != plugin_key_text(&ours) {
                problems.push(problem(
                    Some(name),
                    None,
                    format!(
                        "the keys the spec gives plugin {name} differ between the daemon and the \
                         UI. The UI binds the ones its own reading of the spec gives"
                    ),
                    false,
                ));
            }
        }
        if own.is_none() {
            let root = rb_lua::Root::new(
                rb_lua::Owner::Plugin(name.to_string()),
                format!("{name} keys"),
            );
            for key in &info.keys {
                let opts = key_opts(lua, key.context.as_deref(), key.desc.as_deref());
                let outcome = opts.and_then(|opts| {
                    host.vm.with_root(root.clone(), || {
                        set.call::<()>((
                            key.mode.as_str(),
                            key.key.as_str(),
                            key.action.as_str(),
                            opts,
                        ))
                    })
                });
                if let Err(error) = outcome {
                    problems.push(problem(
                        Some(name),
                        None,
                        format!("key {} {}: {error}", key.mode, key.key),
                        false,
                    ));
                }
            }
        }
        for (index, key) in own.into_iter().flatten().enumerate() {
            let layer = Layer::of(key.layer);
            let label = format!("{name} keys");
            let outcome = as_layer(host, layer, &label, || {
                let opts = key_opts(lua, key.context.as_deref(), key.desc.as_deref())?;
                let action = match &key.rhs {
                    KeyRhs::Action(action) => action.clone(),
                    KeyRhs::Fn(function) => {
                        let id = format!("spec.{name}.{index}.{}", key.lhs.to_lowercase())
                            .replace(['<', '>'], "")
                            .replace(
                                |c: char| !(c.is_ascii_alphanumeric() || "_.:-".contains(c)),
                                "-",
                            );
                        let options = lua.create_table()?;
                        options.set("description", key.desc.clone().unwrap_or_default())?;
                        register.call::<()>((id.clone(), function.clone(), options))?;
                        id
                    }
                };
                for mode in &key.modes {
                    set.call::<()>((
                        mode.as_str(),
                        key.lhs.as_str(),
                        action.as_str(),
                        opts.clone(),
                    ))?;
                }
                Ok(())
            });
            if let Err(error) = outcome {
                problems.push(problem(
                    Some(name),
                    None,
                    format!("key {}: {error}", key.lhs),
                    true,
                ));
            }
        }
    }
}

fn key_opts(lua: &Lua, context: Option<&str>, desc: Option<&str>) -> mlua::Result<Table> {
    let opts = lua.create_table()?;
    if let Some(context) = context {
        opts.set("context", context)?;
    }
    if let Some(desc) = desc {
        opts.set("desc", desc)?;
    }
    Ok(opts)
}

/// Run the scripts of `dir` of every plugin in order, skipping the ones in
/// `failed`. A script that errors stops its plugin and the rest load.
fn run_dir(
    host: &UiLuaHost,
    plugins: &[UiPlugin],
    dir: &str,
    failed: &mut BTreeSet<String>,
    problems: &mut Vec<UiLoadProblem>,
) {
    for plugin in plugins {
        host.registries
            .plugin_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(plugin.name().to_string(), plugin.root_kind());
        if failed.contains(plugin.name()) {
            continue;
        }
        for rel in scripts(&plugin.root, dir) {
            let Some(source) = plugin.root.read(&rel) else {
                continue;
            };
            let chunk = plugin.chunk(&rel);
            let root = Root::new(LuaOwner::Plugin(plugin.name().to_string()), chunk.clone());
            let budget = host.vm.budgets().load;
            let outcome = host
                .vm
                .with_root(root, || host.vm.run_chunk(&chunk, &source, budget));
            if let Err(error) = outcome {
                failed.insert(plugin.name().to_string());
                problems.push(problem(
                    Some(plugin.name()),
                    Some(&rel),
                    format!("{chunk}: {error}"),
                    true,
                ));
                break;
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::OnceLock;

    /// The runtime and the in-tree plugins read from `runtime/` and
    /// `plugins/` of the repository into a table like the one the binary
    /// embeds, so a test loads the real files.
    pub(crate) fn bundle() -> Bundle {
        static TABLE: OnceLock<Bundle> = OnceLock::new();
        TABLE.get_or_init(|| {
            fn walk(root: &Path, dir: &Path, out: &mut Vec<(&'static str, &'static str)>) {
                let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    let path = entry.path();
                    if path.is_dir() {
                        walk(root, &path, out);
                    } else if let Ok(text) = std::fs::read_to_string(&path) {
                        let rel = path
                            .strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .to_string();
                        out.push((
                            Box::leak(rel.into_boxed_str()),
                            Box::leak(text.into_boxed_str()),
                        ));
                    }
                }
            }
            let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let mut out = Vec::new();
            for dir in ["runtime", "plugins"] {
                walk(&repo, &repo.join(dir), &mut out);
            }
            out.retain(|(path, _)| !path.starts_with("runtime/doc/"));
            Box::leak(out.into_boxed_slice())
        })
    }

    pub(crate) fn sources(config_dir: &Path) -> UiPluginSources {
        UiPluginSources {
            bundle: bundle(),
            config_dir: config_dir.to_path_buf(),
        }
    }

    impl UiLuaHost {
        /// Load the UI halves of the in-tree plugins into this host, with no
        /// user files: the module roots, each plugin's `ui/` scripts, setup and
        /// `after/ui/` scripts. A failing plugin is an error.
        pub fn load_stdlib(&self) -> Result<()> {
            let plugins = test_support::sources(Path::new("")).bundled();
            self.load_plugin_halves(&plugins)
        }

        /// [`load_stdlib`](Self::load_stdlib) for `plugins`.
        pub(crate) fn load_plugin_halves(&self, plugins: &[UiPlugin]) -> Result<()> {
            let modules: Vec<PluginModules> = plugins
                .iter()
                .map(|p| PluginModules {
                    name: p.name().to_string(),
                    rank: p.rank(),
                    root: p.root.clone(),
                })
                .collect();
            let roots = rb_lua::plugins::module_roots(Vec::new(), &modules);
            rb_lua::runtime_path::set_module_roots(&self.lua, roots).map_err(lua_err)?;
            let api = PluginApi::of(&self.lua);
            api.set_plugins(
                plugins
                    .iter()
                    .map(|p| KnownPlugin {
                        name: p.name().to_string(),
                        info: serde_json::to_value(&p.info).unwrap_or_default(),
                        root: p.root.clone(),
                        opts: p.info.opts.as_object().cloned().unwrap_or_default(),
                    })
                    .collect(),
            );
            let mut failed = BTreeSet::new();
            let mut problems = Vec::new();
            run_dir(self, plugins, "ui", &mut failed, &mut problems);
            for plugin in plugins.iter().filter(|p| !failed.contains(p.name())) {
                api.run_setup(&self.vm, plugin.name(), self.vm.budgets().load)
                    .map_err(lua_err)?;
            }
            run_dir(self, plugins, "after/ui", &mut failed, &mut problems);
            match problems.first() {
                Some(first) => Err(anyhow!("{}", first.message)),
                None => Ok(()),
            }
        }
    }
}
