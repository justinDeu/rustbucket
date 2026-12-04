//! The plugin spec (overhaul decision 4), as lazy.nvim has it:
//! `rb.plugins.setup({ spec = {...} })` or `rb.plugins.setup("plugins")`.
//!
//! The binding parses while the user's or the project's files run, so an
//! error points at the file that wrote it and an `import` reads its modules
//! through `require`, with the trusted bytes of a project. What it records is
//! one [`Fragment`] per entry. The host merges the fragments of one plugin
//! with [`merge`] and acts on the result: it folds [`PluginSpec::enabled`]
//! into the set it resolves, makes the options with
//! [`PluginSpec::final_opts`] before any plugin code runs, runs every
//! `init`, then each plugin's `config` in dependency order.
//!
//! Functions stay Lua values of the VM that ran the file. Each VM evaluates
//! the files once and holds its own spec: nothing here crosses a VM.

use crate::attribution;
use crate::plugin_options::{OptionLayer, OptionProblem, OptionSpec, apply_layer};
use crate::shared::lock;
use mlua::{Function, Lua, Table, Value};
use rb_schema::plugin::PluginKey;
use serde_json::{Map, Value as Json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// The file a fragment came from, lowest first. The rank of a spec key is
/// its layer's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpecLayer {
    /// `<config>/init.lua` and what it requires.
    User,
    /// A project's `.rustbucket/init.lua`.
    Project,
    /// A project's `.rustbucket/init.local.lua`.
    ProjectLocal,
}

impl SpecLayer {
    /// Who code of this layer runs as.
    pub fn owner(self) -> crate::Owner {
        match self {
            Self::User => crate::Owner::User,
            Self::Project | Self::ProjectLocal => crate::Owner::Project,
        }
    }

    /// `user`, `project` or `project-local`.
    pub fn key(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::ProjectLocal => "project-local",
        }
    }

    /// Where its relative module names and `dir` paths resolve: the user's
    /// config directory or the project's `.rustbucket/`.
    fn module_origin(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project | Self::ProjectLocal => "project",
        }
    }
}

/// A bool or a function of the plugin that returns one.
#[derive(Clone, Debug)]
pub enum Toggle {
    Bool(bool),
    Fn(Function),
}

/// One fragment's `opts`.
#[derive(Clone, Debug)]
pub enum Opts {
    Table(Map<String, Json>),
    /// `function(plugin, opts)`: edits `opts` or returns new ones.
    Fn(Function),
}

/// What a spec key does.
#[derive(Clone, Debug)]
pub enum KeyRhs {
    /// An action name, or a `/command`.
    Action(String),
    Fn(Function),
}

/// One entry of `keys`.
#[derive(Clone, Debug)]
pub struct SpecKey {
    pub lhs: String,
    pub rhs: KeyRhs,
    pub modes: Vec<String>,
    pub desc: Option<String>,
    pub context: Option<String>,
    pub layer: SpecLayer,
}

impl SpecKey {
    /// The key as data, one per mode, for `PluginInfo`.
    pub fn info(&self) -> Vec<PluginKey> {
        self.modes
            .iter()
            .map(|mode| PluginKey {
                mode: mode.clone(),
                key: self.lhs.clone(),
                action: match &self.rhs {
                    KeyRhs::Action(action) => action.clone(),
                    KeyRhs::Fn(_) => String::new(),
                },
                desc: self.desc.clone(),
                context: self.context.clone(),
                layer: Some(self.layer.key().to_string()),
                function: matches!(self.rhs, KeyRhs::Fn(_)),
            })
            .collect()
    }
}

/// The mode a spec key binds in when it names none: where the composer
/// types.
pub const DEFAULT_KEY_MODE: &str = "insert";

/// One spec entry as a file wrote it.
#[derive(Clone, Debug)]
pub struct Fragment {
    pub name: String,
    pub layer: SpecLayer,
    /// The chunk that called `rb.plugins.setup`, or the imported module.
    pub source: String,
    pub dir: Option<String>,
    pub enabled: Option<Toggle>,
    pub cond: Option<Toggle>,
    pub dependencies: Vec<String>,
    pub opts: Option<Opts>,
    /// `config`: `function(plugin, opts)`, run in every VM.
    pub config: Option<Function>,
    pub init: Option<Function>,
    /// `Some(empty)` for `keys = false`.
    pub keys: Option<Vec<SpecKey>>,
    pub grants: Option<Vec<String>>,
    /// The ceiling of the plugin's `hooks.json` timeouts, in milliseconds.
    /// The user's spec only.
    pub hook_timeout_max_ms: Option<u64>,
}

impl Fragment {
    fn new(name: String, layer: SpecLayer, source: String) -> Self {
        Self {
            name,
            layer,
            source,
            dir: None,
            enabled: None,
            cond: None,
            dependencies: Vec::new(),
            opts: None,
            config: None,
            init: None,
            keys: None,
            grants: None,
            hook_timeout_max_ms: None,
        }
    }
}

/// The fragments of one plugin, merged. `opts`, `dependencies` and `keys`
/// merge across fragments; every other field takes the later fragment's.
#[derive(Clone, Debug)]
pub struct PluginSpec {
    pub name: String,
    /// Every layer that names the plugin, and the files that did.
    pub layers: BTreeSet<SpecLayer>,
    pub sources: Vec<String>,
    /// `dir` and the layer that set it.
    pub dir: Option<(String, SpecLayer)>,
    /// `enabled` and `cond`, each with the layer whose file set it, which a
    /// function runs as.
    pub enabled: Option<(SpecLayer, Toggle)>,
    pub cond: Option<(SpecLayer, Toggle)>,
    pub dependencies: Vec<String>,
    /// Every fragment's `opts`, in order, with its layer and file.
    pub opts: Vec<(SpecLayer, String, Opts)>,
    /// `config` and the layer whose file set it, which it runs as. Every VM
    /// runs it; a line for one VM tests `rb.vm.kind`.
    pub config: Option<(SpecLayer, Function)>,
    /// `init` and the layer whose file set it.
    pub init: Option<(SpecLayer, Function)>,
    pub keys: Option<Vec<SpecKey>>,
    pub grants: Option<Vec<String>>,
    pub hook_timeout_max_ms: Option<u64>,
}

/// How a loader runs a spec function as the fragment's layer: it gets the
/// layer, a label and the call, and may open that layer's registration
/// window around it. [`run_plain`] just calls.
pub type LayerRun<'a> =
    &'a dyn Fn(SpecLayer, &str, &mut dyn FnMut() -> mlua::Result<Value>) -> mlua::Result<Value>;

/// The runner that adds nothing around the call.
pub fn run_plain(
    _layer: SpecLayer,
    _label: &str,
    call: &mut dyn FnMut() -> mlua::Result<Value>,
) -> mlua::Result<Value> {
    call()
}

impl PluginSpec {
    /// Whether the spec turns the plugin on (`Some(true)`), off
    /// (`Some(false)`, with the field that did it). Naming a plugin turns it
    /// on, unless `enabled` or `cond` says no. A function gets `plugin` and
    /// runs as its fragment's layer.
    pub fn enabled(&self, lua: &Lua, plugin: &Table) -> mlua::Result<(bool, Option<&'static str>)> {
        self.enabled_with(lua, plugin, &run_plain)
    }

    /// [`enabled`](Self::enabled), with each function run through `run`.
    pub fn enabled_with(
        &self,
        lua: &Lua,
        plugin: &Table,
        run: LayerRun<'_>,
    ) -> mlua::Result<(bool, Option<&'static str>)> {
        for (field, toggle) in [("enabled", &self.enabled), ("cond", &self.cond)] {
            let on = match toggle {
                None => true,
                Some((_, Toggle::Bool(flag))) => *flag,
                Some((layer, Toggle::Fn(function))) => {
                    let root = crate::Root::new(layer.owner(), format!("{} {field}", self.name));
                    let value: Value = run(*layer, &format!("{} {field}", self.name), &mut || {
                        crate::attribution::with_root(lua, root.clone(), || {
                            function.call(plugin.clone())
                        })
                    })?;
                    match value {
                        Value::Boolean(flag) => flag,
                        Value::Nil => false,
                        _ => {
                            return Err(spec_error(format!(
                                "{}: {field} must return true or false",
                                self.name
                            )));
                        }
                    }
                }
            };
            if !on {
                return Ok((false, Some(field)));
            }
        }
        Ok((true, None))
    }

    /// The options the plugin runs with: `base` (the manifest defaults and
    /// the layers below the spec) with each fragment's `opts` on top, in
    /// order. A table merges key by key. A function gets `plugin` and a copy
    /// of the options so far and runs as its fragment's layer; the copy it
    /// edited, or the table it returns over the manifest defaults, replaces
    /// them. A value the schema refuses is a problem, as `apply_layer`
    /// reports it, and the key keeps what it had.
    pub fn final_opts(
        &self,
        lua: &Lua,
        plugin: &Table,
        specs: &BTreeMap<String, OptionSpec>,
        base: Map<String, Json>,
        problems: &mut Vec<OptionProblem>,
    ) -> mlua::Result<Map<String, Json>> {
        self.final_opts_with(lua, plugin, specs, base, problems, &run_plain)
    }

    /// [`final_opts`](Self::final_opts), with each function run through `run`.
    pub fn final_opts_with(
        &self,
        lua: &Lua,
        plugin: &Table,
        specs: &BTreeMap<String, OptionSpec>,
        base: Map<String, Json>,
        problems: &mut Vec<OptionProblem>,
        run: LayerRun<'_>,
    ) -> mlua::Result<Map<String, Json>> {
        let mut all = base;
        let defaults = crate::plugin_options::defaults_of(specs);
        for (layer, source, opts) in &self.opts {
            match opts {
                Opts::Table(table) => apply_layer(
                    specs,
                    &mut all,
                    &OptionLayer {
                        layer: source,
                        opts: table,
                    },
                    problems,
                ),
                Opts::Fn(function) => {
                    let current =
                        match crate::opt_value::opts_to_lua(lua, &Json::Object(all.clone()))? {
                            Value::Table(table) => table,
                            _ => lua.create_table()?,
                        };
                    let root = crate::Root::new(layer.owner(), format!("{} opts", self.name));
                    let returned: Value = run(*layer, &format!("{} opts", self.name), &mut || {
                        crate::attribution::with_root(lua, root.clone(), || {
                            function.call((plugin.clone(), current.clone()))
                        })
                    })?;
                    let result = match returned {
                        Value::Nil => Value::Table(current),
                        Value::Table(table) => Value::Table(table),
                        _ => {
                            return Err(spec_error(format!(
                                "{}: an opts function returns a table or nothing",
                                self.name
                            )));
                        }
                    };
                    let result = opts_map(lua, &result, &format!("{}: opts", self.name))?;
                    // What it returns replaces the options: a key it leaves
                    // out is back to the manifest's default, and one the
                    // schema refuses keeps what it had.
                    let mut next = defaults.clone();
                    let mut refused = Vec::new();
                    apply_layer(
                        specs,
                        &mut next,
                        &OptionLayer {
                            layer: source,
                            opts: &result,
                        },
                        &mut refused,
                    );
                    for problem in refused.iter().filter(|p| p.rejected) {
                        match all.get(&problem.key) {
                            Some(kept) => {
                                next.insert(problem.key.clone(), kept.clone());
                            }
                            None => {
                                next.remove(&problem.key);
                            }
                        }
                    }
                    problems.extend(refused);
                    all = next;
                }
            }
        }
        Ok(all)
    }
}

/// Merge fragments by plugin, in the order each plugin first appears.
pub fn merge(fragments: &[Fragment]) -> Vec<PluginSpec> {
    let mut order: Vec<String> = Vec::new();
    let mut by_name: BTreeMap<String, PluginSpec> = BTreeMap::new();
    for fragment in fragments {
        let spec = by_name.entry(fragment.name.clone()).or_insert_with(|| {
            order.push(fragment.name.clone());
            PluginSpec {
                name: fragment.name.clone(),
                layers: BTreeSet::new(),
                sources: Vec::new(),
                dir: None,
                enabled: None,
                cond: None,
                dependencies: Vec::new(),
                opts: Vec::new(),
                config: None,
                init: None,
                keys: None,
                grants: None,
                hook_timeout_max_ms: None,
            }
        });
        spec.layers.insert(fragment.layer);
        if !spec.sources.contains(&fragment.source) {
            spec.sources.push(fragment.source.clone());
        }
        if let Some(dir) = &fragment.dir {
            spec.dir = Some((dir.clone(), fragment.layer));
        }
        if let Some(toggle) = &fragment.enabled {
            spec.enabled = Some((fragment.layer, toggle.clone()));
        }
        if let Some(toggle) = &fragment.cond {
            spec.cond = Some((fragment.layer, toggle.clone()));
        }
        for dependency in &fragment.dependencies {
            if !spec.dependencies.contains(dependency) {
                spec.dependencies.push(dependency.clone());
            }
        }
        if let Some(opts) = &fragment.opts {
            spec.opts
                .push((fragment.layer, fragment.source.clone(), opts.clone()));
        }
        if let Some(config) = &fragment.config {
            spec.config = Some((fragment.layer, config.clone()));
        }
        if let Some(init) = &fragment.init {
            spec.init = Some((fragment.layer, init.clone()));
        }
        if let Some(keys) = &fragment.keys {
            spec.keys
                .get_or_insert_with(Vec::new)
                .extend(keys.iter().cloned());
        }
        if let Some(grants) = &fragment.grants {
            spec.grants = Some(grants.clone());
        }
        if let Some(ms) = fragment.hook_timeout_max_ms {
            spec.hook_timeout_max_ms = Some(ms);
        }
    }
    order
        .into_iter()
        .filter_map(|name| by_name.remove(&name))
        .collect()
}

/// A spec entry that was left out, and why. The rest of the spec stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpecProblem {
    /// The file or module whose spec named it.
    pub source: String,
    pub message: String,
}

#[derive(Default)]
struct State {
    fragments: Vec<Fragment>,
    /// Entries left out, until the host takes them.
    problems: Vec<SpecProblem>,
    /// The layer whose file runs now. `None`: no file may call setup.
    layer: Option<SpecLayer>,
    /// Layers that called setup already.
    called: BTreeSet<SpecLayer>,
    /// The plugins found outside the runtime. One named like a runtime
    /// component replaces it, and a spec may name it.
    found: BTreeSet<String>,
}

/// The spec of one VM. The host reaches it through [`SpecApi::of`].
#[derive(Clone, Default)]
pub struct SpecApi {
    state: Arc<Mutex<State>>,
}

impl SpecApi {
    pub fn of(lua: &Lua) -> Self {
        if let Some(api) = lua.app_data_ref::<SpecApi>() {
            return api.clone();
        }
        let api = SpecApi::default();
        lua.set_app_data(api.clone());
        api
    }

    /// Say which layer's file runs next, or `None` once the files have run.
    /// `rb.plugins.setup` works only while a layer is set.
    pub fn set_layer(&self, layer: Option<SpecLayer>) {
        lock(&self.state).layer = layer;
    }

    /// The layer whose `init.lua` runs now, if one does.
    pub fn layer(&self) -> Option<SpecLayer> {
        lock(&self.state).layer
    }

    /// Every fragment recorded, in the order the files wrote them.
    pub fn fragments(&self) -> Vec<Fragment> {
        lock(&self.state).fragments.clone()
    }

    /// The fragments merged by plugin.
    pub fn merged(&self) -> Vec<PluginSpec> {
        merge(&lock(&self.state).fragments)
    }

    /// Say which plugins were found outside the runtime: a spec may name
    /// one that replaces a runtime component.
    pub fn add_found(&self, names: impl IntoIterator<Item = String>) {
        lock(&self.state).found.extend(names);
    }

    /// The entries left out since the last call: each names a runtime
    /// component, which no spec names.
    pub fn take_problems(&self) -> Vec<SpecProblem> {
        std::mem::take(&mut lock(&self.state).problems)
    }

    /// Whether any layer called setup.
    pub fn is_empty(&self) -> bool {
        lock(&self.state).called.is_empty()
    }

    /// Record the fragments `spec` holds as if `layer`'s file wrote them,
    /// for hosts and tests that hand a spec over from Rust.
    pub fn record(
        &self,
        lua: &Lua,
        layer: SpecLayer,
        spec: Value,
        source: &str,
    ) -> mlua::Result<()> {
        let mut fragments = Vec::new();
        let mut problems = Vec::new();
        let found = lock(&self.state).found.clone();
        let mut parser = Parser {
            lua,
            layer,
            fragments: &mut fragments,
            problems: &mut problems,
            importing: BTreeSet::new(),
            found: &found,
        };
        parser.entries(spec, source)?;
        let mut state = lock(&self.state);
        state.fragments.extend(fragments);
        state.problems.extend(problems);
        Ok(())
    }
}

fn spec_error(message: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("rb.plugins.setup: {message}"))
}

/// Fields that ask for lazy loading, which rustbucket does not do.
const LAZY_FIELDS: &[&str] = &["event", "cmd", "ft", "lazy"];

const FIELDS: &[&str] = &[
    "dir",
    "enabled",
    "cond",
    "dependencies",
    "opts",
    "config",
    "init",
    "keys",
    "grants",
    "hook_timeout_max_ms",
];

struct Parser<'a> {
    lua: &'a Lua,
    layer: SpecLayer,
    fragments: &'a mut Vec<Fragment>,
    /// Entries left out: a runtime component is never named.
    problems: &'a mut Vec<SpecProblem>,
    /// Modules an `import` is reading, against a cycle.
    importing: BTreeSet<String>,
    /// The plugins found outside the runtime.
    found: &'a BTreeSet<String>,
}

impl Parser<'_> {
    /// A list of entries, or one entry.
    fn entries(&mut self, value: Value, source: &str) -> mlua::Result<()> {
        let table = match value {
            Value::Table(table) => table,
            Value::String(name) => {
                return self.entry(Value::String(name), source);
            }
            other => {
                return Err(spec_error(format!(
                    "{source}: a spec is a table, not {}",
                    other.type_name()
                )));
            }
        };
        if is_entry(&table)? {
            return self.entry(Value::Table(table), source);
        }
        for pair in table.pairs::<Value, Value>() {
            let (key, value) = pair?;
            if !matches!(key, Value::Integer(_)) {
                return Err(spec_error(format!(
                    "{source}: a list of specs has only positional entries, found key {}",
                    key_text(&key)
                )));
            }
            self.entry(value, source)?;
        }
        Ok(())
    }

    fn entry(&mut self, value: Value, source: &str) -> mlua::Result<()> {
        let table = match value {
            Value::String(name) => {
                let name = checked_name(&name.to_str()?, source)?;
                if !self.runtime(&name, false, source) {
                    self.fragments
                        .push(Fragment::new(name, self.layer, source.into()));
                }
                return Ok(());
            }
            Value::Table(table) => table,
            other => {
                return Err(spec_error(format!(
                    "{source}: a spec entry is a table or a plugin name, not {}",
                    other.type_name()
                )));
            }
        };
        if let Value::String(module) = table.raw_get::<Value>("import")? {
            for pair in table.pairs::<Value, Value>() {
                let (key, _) = pair?;
                if !matches!(&key, Value::String(name) if name.as_bytes() == b"import") {
                    return Err(spec_error(format!(
                        "{source}: an import entry has only `import`, found {}",
                        key_text(&key)
                    )));
                }
            }
            return self.import(&module.to_str()?, source);
        }
        let name = match table.raw_get::<Value>(1)? {
            Value::String(name) => Some(checked_name(&name.to_str()?, source)?),
            Value::Nil => None,
            other => {
                return Err(spec_error(format!(
                    "{source}: [1] is the plugin's name, not {}",
                    other.type_name()
                )));
            }
        };
        let dir = match table.raw_get::<Value>("dir")? {
            Value::Nil => None,
            Value::String(dir) => Some(dir.to_str()?.to_string()),
            other => {
                return Err(spec_error(format!(
                    "{source}: dir is a path, not {}",
                    other.type_name()
                )));
            }
        };
        let name = match (name, &dir) {
            (Some(name), _) => name,
            (None, Some(dir)) => {
                let base = dir.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                checked_name(base, source)?
            }
            (None, None) => {
                return Err(spec_error(format!(
                    "{source}: a spec entry names its plugin in [1], or gives a dir"
                )));
            }
        };
        if self.runtime(&name, dir.is_some(), source) {
            return Ok(());
        }
        let at = format!("{source}: {name}");
        let mut fragment = Fragment::new(name, self.layer, source.into());
        fragment.dir = dir;
        for pair in table.pairs::<Value, Value>() {
            let (key, value) = pair?;
            let field = match &key {
                Value::Integer(1) => continue,
                Value::String(field) => field.to_str()?.to_string(),
                other => {
                    return Err(spec_error(format!(
                        "{at}: unknown field {}",
                        key_text(other)
                    )));
                }
            };
            if LAZY_FIELDS.contains(&field.as_str()) {
                return Err(spec_error(format!(
                    "{at}: `{field}` asks for lazy loading, and rustbucket does not lazy-load: \
                     every enabled plugin loads at start. Remove the field"
                )));
            }
            if !FIELDS.contains(&field.as_str()) {
                return Err(spec_error(format!(
                    "{at}: unknown field `{field}`. A spec entry takes [1], {}",
                    FIELDS.join(", ")
                )));
            }
            match field.as_str() {
                "dir" => {}
                "enabled" => fragment.enabled = Some(toggle(value, &at, "enabled")?),
                "cond" => fragment.cond = Some(toggle(value, &at, "cond")?),
                "dependencies" => self.dependencies(value, &at, source, &mut fragment)?,
                "opts" => {
                    fragment.opts = Some(match value {
                        Value::Function(function) => Opts::Fn(function),
                        value @ Value::Table(_) => {
                            Opts::Table(opts_map(self.lua, &value, &format!("{at}: opts"))?)
                        }
                        other => {
                            return Err(spec_error(format!(
                                "{at}: opts is a table or a function, not {}",
                                other.type_name()
                            )));
                        }
                    })
                }
                "config" => fragment.config = Some(config(value, &at)?),
                "init" => match value {
                    Value::Function(function) => fragment.init = Some(function),
                    other => {
                        return Err(spec_error(format!(
                            "{at}: init is a function, not {}",
                            other.type_name()
                        )));
                    }
                },
                "keys" => fragment.keys = Some(self.keys(value, &at)?),
                "grants" => {
                    // An error of the file that leaves the rest of the entry,
                    // and the rest of the file, to load.
                    if self.layer != SpecLayer::User {
                        self.problems.push(SpecProblem {
                            source: source.to_string(),
                            message: format!(
                                "{at}: grants are the user's to give. A project's spec cannot \
                                 set them, so they are left out; put them in the user's init.lua"
                            ),
                        });
                        continue;
                    }
                    fragment.grants = Some(strings(value, &format!("{at}: grants"))?);
                }
                "hook_timeout_max_ms" => {
                    if self.layer != SpecLayer::User {
                        return Err(spec_error(format!(
                            "{at}: hook_timeout_max_ms is the user's to raise. A project's spec \
                             cannot set it; put it in the user's init.lua"
                        )));
                    }
                    fragment.hook_timeout_max_ms = Some(match value {
                        Value::Integer(ms) if ms > 0 => ms as u64,
                        other => {
                            return Err(spec_error(format!(
                                "{at}: hook_timeout_max_ms is a positive whole number of \
                                 milliseconds, not {}",
                                other.type_name()
                            )));
                        }
                    });
                }
                _ => unreachable!("every field is matched"),
            }
        }
        if fragment.dir.is_some() && self.layer != SpecLayer::User {
            return Err(spec_error(format!(
                "{at}: dir is for the user's files. A project's plugins go under \
                 .rustbucket/plugins/, where trust covers them"
            )));
        }
        self.fragments.push(fragment);
        Ok(())
    }

    /// Whether `name` is the runtime's own: the entry is left out and the
    /// problem names what configures it. A plugin found outside the runtime
    /// that has the name replaces the component, and the entry is that
    /// plugin's, as is an entry that gives its own `dir`.
    fn runtime(&mut self, name: &str, has_dir: bool, source: &str) -> bool {
        if has_dir || self.found.contains(name) {
            return false;
        }
        let message = if name == crate::config_runtime::OLD_UI {
            crate::config_runtime::old_ui_in_spec()
        } else if let Some(component) = crate::config_runtime::component(name) {
            crate::config_runtime::named_in_spec(component)
        } else {
            return false;
        };
        self.problems.push(SpecProblem {
            source: source.to_string(),
            message,
        });
        true
    }

    fn dependencies(
        &mut self,
        value: Value,
        at: &str,
        source: &str,
        fragment: &mut Fragment,
    ) -> mlua::Result<()> {
        let list = match value {
            Value::String(name) => {
                let name = checked_name(&name.to_str()?, source)?;
                // The runtime always loads before what needs it.
                if crate::config_runtime::component(&name).is_none() || self.found.contains(&name) {
                    fragment.dependencies.push(name);
                }
                return Ok(());
            }
            Value::Table(list) => list,
            other => {
                return Err(spec_error(format!(
                    "{at}: dependencies is a list, not {}",
                    other.type_name()
                )));
            }
        };
        for value in list.sequence_values::<Value>() {
            match value? {
                Value::String(name) => {
                    let name = checked_name(&name.to_str()?, source)?;
                    if crate::config_runtime::component(&name).is_none()
                        || self.found.contains(&name)
                    {
                        fragment.dependencies.push(name);
                    }
                }
                // An inline spec of the dependency.
                Value::Table(table) => {
                    let before = self.fragments.len();
                    self.entry(Value::Table(table), source)?;
                    if let Some(added) = self.fragments.get(before) {
                        fragment.dependencies.push(added.name.clone());
                    }
                }
                other => {
                    return Err(spec_error(format!(
                        "{at}: a dependency is a name or a spec, not {}",
                        other.type_name()
                    )));
                }
            }
        }
        Ok(())
    }

    fn keys(&self, value: Value, at: &str) -> mlua::Result<Vec<SpecKey>> {
        let list = match value {
            Value::Boolean(false) => return Ok(Vec::new()),
            Value::Table(list) => list,
            other => {
                return Err(spec_error(format!(
                    "{at}: keys is a list or false, not {}",
                    other.type_name()
                )));
            }
        };
        let mut keys = Vec::new();
        for (index, value) in list.sequence_values::<Value>().enumerate() {
            let here = format!("{at}: keys[{}]", index + 1);
            let Value::Table(entry) = value? else {
                return Err(spec_error(format!(
                    "{here}: a key is {{ lhs, rhs, mode =, desc = }}"
                )));
            };
            let lhs = match entry.raw_get::<Value>(1)? {
                Value::String(lhs) if !lhs.as_bytes().is_empty() => lhs.to_str()?.to_string(),
                _ => return Err(spec_error(format!("{here}: [1] is the key, a string"))),
            };
            let rhs = match entry.raw_get::<Value>(2)? {
                Value::String(rhs) if !rhs.as_bytes().is_empty() => {
                    KeyRhs::Action(rhs.to_str()?.to_string())
                }
                Value::Function(function) => KeyRhs::Fn(function),
                _ => {
                    return Err(spec_error(format!(
                        "{here}: [2] is an action name, a /command or a function. Use \
                         keys = false to drop the plugin's defaults"
                    )));
                }
            };
            let mut key = SpecKey {
                lhs,
                rhs,
                modes: vec![DEFAULT_KEY_MODE.to_string()],
                desc: None,
                context: None,
                layer: self.layer,
            };
            for pair in entry.pairs::<Value, Value>() {
                let (field, value) = pair?;
                match &field {
                    Value::Integer(1 | 2) => {}
                    Value::String(name) => match name.to_str()?.as_ref() {
                        "mode" => {
                            key.modes = strings(value, &format!("{here}: mode"))?;
                            if key.modes.is_empty() {
                                return Err(spec_error(format!("{here}: mode names a mode")));
                            }
                        }
                        "desc" => key.desc = Some(string(value, &format!("{here}: desc"))?),
                        "context" => {
                            key.context = Some(string(value, &format!("{here}: context"))?)
                        }
                        other => {
                            return Err(spec_error(format!(
                                "{here}: unknown field `{other}`. A key takes [1], [2], mode, \
                                 desc, context"
                            )));
                        }
                    },
                    other => {
                        return Err(spec_error(format!(
                            "{here}: unknown field {}",
                            key_text(other)
                        )));
                    }
                }
            }
            keys.push(key);
        }
        Ok(keys)
    }

    /// `{ import = "mod" }`: `lua/<mod>.lua`, `lua/<mod>/init.lua` and
    /// every other `lua/<mod>/*.lua` of the layer's config root, sorted by
    /// module name as lazy.nvim does (so `init.lua`, which is `mod`, comes
    /// first), each returning a spec or a list of them.
    fn import(&mut self, module: &str, source: &str) -> mlua::Result<()> {
        if !self.importing.insert(module.to_string()) {
            return Err(spec_error(format!(
                "{source}: import {module:?} imports itself"
            )));
        }
        let (root, modules) = import_modules(self.lua, self.layer, module)
            .map_err(|e| spec_error(format!("{source}: import {module:?}: {e}")))?;
        if modules.is_empty() {
            return Err(spec_error(format!(
                "{source}: import {module:?}: no lua/{}.lua and no lua/{}/ in the {} config",
                module.replace('.', "/"),
                module.replace('.', "/"),
                self.layer.module_origin()
            )));
        }
        // Each layer reads its own files: through its root alone and past
        // `package.loaded`, so a project's `plugins.git` is never the user's.
        for name in modules {
            let found = root
                .as_ref()
                .map(|root| crate::runtime_path::resolve(std::slice::from_ref(root), &name))
                .transpose()
                .map_err(spec_error)?
                .flatten()
                .ok_or_else(|| spec_error(format!("module {name}: not found")))?;
            let text = found.read().map_err(spec_error)?;
            let chunk = format!("@{}", found.display());
            let value: Value = self.lua.load(&text).set_name(chunk).call(name.as_str())?;
            match value {
                // A module that returns nothing `require`s as `true`.
                Value::Boolean(true) | Value::Nil => {
                    return Err(spec_error(format!(
                        "module {name}: an imported module returns a spec or a list of specs"
                    )));
                }
                value => self.entries(value, &format!("module {name}"))?,
            }
        }
        self.importing.remove(module);
        Ok(())
    }
}

/// The modules an `import` of `module` reads, by name, sorted, and the root
/// of the layer's config they come from.
fn import_modules(
    lua: &Lua,
    layer: SpecLayer,
    module: &str,
) -> Result<(Option<crate::ModuleRoot>, Vec<String>), String> {
    if module.is_empty()
        || !module.split('.').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
    {
        return Err("not a module name".into());
    }
    let roots = crate::runtime_path::module_roots(lua).map_err(|e| e.to_string())?;
    let path = module.replace('.', "/");
    let Some(root) = roots
        .iter()
        .find(|root| root.plugin.is_none() && root.origin == layer.module_origin())
    else {
        return Ok((None, Vec::new()));
    };
    let files: Vec<String> = match (&root.approved, &root.root) {
        (Some(approved), crate::PluginRoot::Config(dir) | crate::PluginRoot::Dir(dir)) => {
            let base = dir.join("lua").join(&path);
            let single = dir.join("lua").join(format!("{path}.lua"));
            let mut names: Vec<String> = approved
                .keys()
                .filter(|file| file.parent() == Some(base.as_path()))
                .filter_map(|file| file.file_name()?.to_str().map(str::to_string))
                .collect();
            if approved.contains_key(&single) {
                names.push(String::new());
            }
            names
        }
        _ => {
            let mut names = root.root.list(&format!("lua/{path}"));
            if root.root.is_file(&format!("lua/{path}.lua")) {
                names.push(String::new());
            }
            names
        }
    };
    let mut modules: Vec<String> = files
        .into_iter()
        .filter_map(|file| {
            if file.is_empty() || file == "init.lua" {
                return Some(module.to_string());
            }
            let stem = file.strip_suffix(".lua")?;
            Some(format!("{module}.{stem}"))
        })
        .collect();
    modules.sort();
    modules.dedup();
    Ok((Some(root.clone()), modules))
}

/// Whether a table is one entry rather than a list of them, as lazy.nvim
/// tells: more than one positional value, or nothing but positional values,
/// is a list.
fn is_entry(table: &Table) -> mlua::Result<bool> {
    if table.raw_len() > 1 {
        return Ok(false);
    }
    let mut only_positional = true;
    for pair in table.pairs::<Value, Value>() {
        if !matches!(pair?.0, Value::Integer(_)) {
            only_positional = false;
            break;
        }
    }
    Ok(!only_positional)
}

fn checked_name(name: &str, source: &str) -> mlua::Result<String> {
    let mut chars = name.chars();
    let valid = name.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if valid {
        Ok(name.to_string())
    } else {
        Err(spec_error(format!(
            "{source}: {name:?} is not a plugin name ([a-z][a-z0-9-]{{0,31}})"
        )))
    }
}

fn key_text(key: &Value) -> String {
    match key {
        Value::String(text) => format!("`{}`", text.to_string_lossy()),
        Value::Integer(n) => format!("[{n}]"),
        other => other.type_name().to_string(),
    }
}

fn toggle(value: Value, at: &str, field: &str) -> mlua::Result<Toggle> {
    match value {
        Value::Boolean(flag) => Ok(Toggle::Bool(flag)),
        Value::Function(function) => Ok(Toggle::Fn(function)),
        other => Err(spec_error(format!(
            "{at}: {field} is true, false or a function, not {}",
            other.type_name()
        ))),
    }
}

fn config(value: Value, at: &str) -> mlua::Result<Function> {
    match value {
        Value::Function(function) => Ok(function),
        Value::Table(_) => Err(spec_error(format!(
            "{at}: config is one function(plugin, opts), which runs in every VM. The table \
             {{ session =, ui =, daemon = }} is gone: write config = function(plugin, opts) \
             ... end and test rb.vm.kind (\"session\", \"ui\" or \"daemon\") for the \
             lines of one VM"
        ))),
        other => Err(spec_error(format!(
            "{at}: config is a function(plugin, opts), not {}",
            other.type_name()
        ))),
    }
}

fn string(value: Value, at: &str) -> mlua::Result<String> {
    match value {
        Value::String(text) => Ok(text.to_str()?.to_string()),
        other => Err(spec_error(format!(
            "{at} is a string, not {}",
            other.type_name()
        ))),
    }
}

/// A string or a list of them.
fn strings(value: Value, at: &str) -> mlua::Result<Vec<String>> {
    match value {
        Value::String(text) => Ok(vec![text.to_str()?.to_string()]),
        Value::Table(list) => list
            .sequence_values::<Value>()
            .map(|value| string(value?, at))
            .collect(),
        other => Err(spec_error(format!(
            "{at} is a string or a list of strings, not {}",
            other.type_name()
        ))),
    }
}

/// An `opts` table as data. A function in it is a marker the VM resolves
/// back to the function (see [`crate::opt_value`]).
fn opts_map(lua: &Lua, value: &Value, at: &str) -> mlua::Result<Map<String, Json>> {
    match crate::opt_value::lua_to_opts(lua, value).map_err(|e| spec_error(format!("{at}: {e}")))? {
        Json::Object(map) => Ok(map),
        // Lua cannot tell `{}` from an empty list.
        Json::Array(list) if list.is_empty() => Ok(Map::new()),
        _ => Err(spec_error(format!("{at} is a table of options by name"))),
    }
}

/// Install `rb.plugins.setup`. [`crate::base::install`] calls it.
pub(crate) fn install(lua: &Lua, rb: &Table) -> mlua::Result<()> {
    let api = SpecApi::of(lua);
    let plugins = lua.create_table()?;
    crate::doc::bind(
        lua,
        &plugins,
        crate::doc::FnDoc::sig(
            "rb.plugins.setup",
            "fun(spec: string|table)",
            "Declare the plugins to load, as lazy.nvim's spec: `{ spec = { ... } }` with entries \
             `{ \"name\", opts =, config =, init =, keys =, dependencies =, enabled =, cond =, \
             dir =, grants =, hook_timeout_max_ms = }` and `{ import = \"plugins\" }`, which reads every \
             `lua/plugins/*.lua`. `rb.plugins.setup(\"plugins\")` is short for that import. Call \
             it once per file, from init.lua, a project's .rustbucket/init.lua or .rustbucket/init.local.lua.",
        )
        .phase(crate::doc::Phase::Reg),
        move |lua, value: Value| {
            let layer = {
                let state = lock(&api.state);
                let layer = state.layer.ok_or_else(|| {
                    spec_error(
                        "call it from init.lua, a project's .rustbucket/init.lua or .rustbucket/init.local.lua, \
                         while the file loads",
                    )
                })?;
                if state.called.contains(&layer) {
                    return Err(spec_error(format!(
                        "the {} config called it already. Call it once and list every plugin \
                         in that spec, or import a module of specs",
                        layer.key()
                    )));
                }
                layer
            };
            if attribution::effective(lua).owner.is_plugin() {
                return Err(spec_error("a plugin cannot declare plugins"));
            }
            let spec = match value {
                Value::String(module) => {
                    let table = lua.create_table()?;
                    table.set("import", module)?;
                    Value::Table(table)
                }
                Value::Table(options) => {
                    let mut spec = Value::Nil;
                    for pair in options.pairs::<Value, Value>() {
                        let (key, value) = pair?;
                        match &key {
                            Value::String(name) if name.as_bytes() == b"spec" => spec = value,
                            other => {
                                return Err(spec_error(format!(
                                    "unknown option {}. It takes {{ spec = {{ ... }} }} or a \
                                     module name",
                                    key_text(other)
                                )));
                            }
                        }
                    }
                    if matches!(spec, Value::Nil) {
                        return Err(spec_error("it takes { spec = { ... } } or a module name"));
                    }
                    spec
                }
                other => {
                    return Err(spec_error(format!(
                        "it takes {{ spec = {{ ... }} }} or a module name, not {}",
                        other.type_name()
                    )));
                }
            };
            // The file and the line of the call, which is where a diagnostic
            // about the spec points.
            let source = {
                let label = attribution::current_root(lua).label;
                match lua.inspect_stack(1, |debug| debug.current_line()).flatten() {
                    Some(line) => format!("{label}:{line}"),
                    None => label,
                }
            };
            let mut fragments = Vec::new();
            let mut problems = Vec::new();
            let found = lock(&api.state).found.clone();
            Parser {
                lua,
                layer,
                fragments: &mut fragments,
                problems: &mut problems,
                importing: BTreeSet::new(),
                found: &found,
            }
            .entries(spec, &source)?;
            let mut state = lock(&api.state);
            state.called.insert(layer);
            state.fragments.extend(fragments);
            state.problems.extend(problems);
            Ok(())
        },
    )?;
    rb.set("plugins", plugins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attribution::{Owner, Root};
    use crate::runtime_path::{ModuleRoot, PluginRoot};
    use crate::{Vm, VmOptions};
    use std::time::Duration;

    fn tests_vm() -> Vm {
        vm()
    }

    fn vm() -> Vm {
        let vm = Vm::new(VmOptions::default()).unwrap();
        crate::base::install(vm.lua()).unwrap();
        vm
    }

    fn run(vm: &Vm, layer: SpecLayer, source: &str) -> mlua::Result<()> {
        let owner = match layer {
            SpecLayer::User => Owner::User,
            _ => Owner::Project,
        };
        let api = SpecApi::of(vm.lua());
        api.set_layer(Some(layer));
        let _window = vm.open_registration(owner.clone());
        let result = vm.with_root(Root::new(owner, "init.lua"), || {
            vm.run_chunk("init.lua", source, Duration::from_secs(5))
        });
        api.set_layer(None);
        result
    }

    fn error(vm: &Vm, source: &str) -> String {
        run(vm, SpecLayer::User, source).unwrap_err().to_string()
    }

    #[test]
    fn fragments_of_one_plugin_merge_opts_dependencies_and_keys() {
        let vm = vm();
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = {
                 { "git", opts = { a = 1 }, dependencies = { "base" },
                   keys = { { "<C-g>", "git.status", desc = "status" } } },
                 "other",
                 { "git", opts = { b = 2 }, dependencies = "extra", enabled = false,
                   keys = { { "<C-h>", function() end, mode = { "insert", "normal" } } } },
               } })"#,
        )
        .unwrap();
        run(
            &vm,
            SpecLayer::Project,
            r#"rb.plugins.setup({ spec = { { "git", enabled = true, opts = { a = 3 } } } })"#,
        )
        .unwrap();
        let merged = SpecApi::of(vm.lua()).merged();
        let names: Vec<&str> = merged.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["git", "other"]);
        let git = &merged[0];
        assert_eq!(git.dependencies, ["base", "extra"]);
        assert_eq!(git.opts.len(), 3);
        assert!(
            matches!(git.enabled, Some((SpecLayer::Project, Toggle::Bool(true)))),
            "later wins"
        );
        assert_eq!(
            git.layers.iter().copied().collect::<Vec<_>>(),
            [SpecLayer::User, SpecLayer::Project]
        );
        let keys: Vec<PluginKey> = git
            .keys
            .as_ref()
            .unwrap()
            .iter()
            .flat_map(SpecKey::info)
            .collect();
        assert_eq!(keys.len(), 3);
        assert_eq!(
            (keys[0].mode.as_str(), keys[0].action.as_str()),
            ("insert", "git.status")
        );
        assert_eq!(keys[0].desc.as_deref(), Some("status"));
        assert!(keys[1].function && keys[2].mode == "normal");
        assert_eq!(keys[0].layer.as_deref(), Some("user"));
    }

    #[test]
    fn keys_false_is_an_empty_replacement() {
        let vm = vm();
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = { { "git", keys = false }, "x" } })"#,
        )
        .unwrap();
        let merged = SpecApi::of(vm.lua()).merged();
        assert_eq!(merged[0].keys.as_ref().map(Vec::len), Some(0));
        assert!(
            merged[1].keys.is_none(),
            "an entry without keys keeps the defaults"
        );
    }

    #[test]
    fn lazy_loading_unknown_fields_and_bad_shapes_are_errors_that_name_them() {
        for (source, expected) in [
            (
                r#"rb.plugins.setup({ spec = { { "git", event = "x" } } })"#,
                "does not lazy-load",
            ),
            (
                r#"rb.plugins.setup({ spec = { { "git", lazy = true } } })"#,
                "`lazy`",
            ),
            (
                r#"rb.plugins.setup({ spec = { { "git", cmd = "G" } } })"#,
                "`cmd`",
            ),
            (
                r#"rb.plugins.setup({ spec = { { "git", ft = "lua" } } })"#,
                "`ft`",
            ),
            (
                r#"rb.plugins.setup({ spec = { { "git", optz = {} } } })"#,
                "unknown field `optz`",
            ),
            (
                r#"rb.plugins.setup({ spec = { { "Git" } } })"#,
                "not a plugin name",
            ),
            (
                r#"rb.plugins.setup({ spec = { { "git", opts = 3 } } })"#,
                "opts is a table",
            ),
            (
                r#"rb.plugins.setup({ spec = { { "git", enabled = "yes" } } })"#,
                "enabled is true",
            ),
            (
                r#"rb.plugins.setup({ spec = { { "git", config = { tui = function() end } } } })"#,
                "config is one function(plugin, opts)",
            ),
            (
                r#"rb.plugins.setup({ spec = { { "git", keys = { { "<C-x>" } } } } })"#,
                "[2] is an action",
            ),
            (
                r#"rb.plugins.setup({ spec = { { "git", keys = { { "<C-x>", "a", modes = "n" } } } } })"#,
                "`modes`",
            ),
            (
                r#"rb.plugins.setup({ specs = {} })"#,
                "unknown option `specs`",
            ),
            (r#"rb.plugins.setup({ spec = { {} } })"#, "names its plugin"),
            ("rb.plugins.setup(3)", "not integer"),
        ] {
            let vm = vm();
            let message = error(&vm, source);
            assert!(message.contains(expected), "{source}: {message}");
        }
    }

    #[test]
    fn a_project_spec_cannot_give_grants_or_dirs() {
        let project = vm();
        // The grants are an error of the file, and the entry loads without
        // them.
        run(
            &project,
            SpecLayer::Project,
            r#"rb.plugins.setup({ spec = { { "git", grants = { "permission_allow" }, opts = { x = 1 } } } })"#,
        )
        .unwrap();
        let api = SpecApi::of(project.lua());
        let problems = api.take_problems();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].message.contains("grants are the user's"),
            "{problems:?}"
        );
        let merged = api.merged();
        assert_eq!(merged[0].name, "git");
        assert!(merged[0].grants.is_none());
        assert!(!merged[0].opts.is_empty(), "the rest of the entry stands");
        let message = run(
            &project,
            SpecLayer::ProjectLocal,
            r#"rb.plugins.setup({ spec = { { dir = "/tmp/x" } } })"#,
        )
        .unwrap_err()
        .to_string();
        assert!(message.contains("dir is for the user's files"), "{message}");
        let user = vm();
        run(
            &user,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = { { dir = "~/dev/my-plugin/", grants = "tool_replace" } } })"#,
        )
        .unwrap();
        let merged = SpecApi::of(user.lua()).merged();
        assert_eq!(
            merged[0].name, "my-plugin",
            "the name falls back to the dir"
        );
        assert_eq!(
            merged[0].grants.as_deref(),
            Some(&["tool_replace".to_string()][..])
        );
    }

    #[test]
    fn setup_runs_once_per_layer_and_only_while_a_file_loads() {
        let vm = vm();
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = { "a" } })"#,
        )
        .unwrap();
        let message = error(&vm, r#"rb.plugins.setup({ spec = { "b" } })"#);
        assert!(message.contains("called it already"), "{message}");
        run(
            &vm,
            SpecLayer::Project,
            r#"rb.plugins.setup({ spec = { "b" } })"#,
        )
        .unwrap();
        let late = vm
            .with_root(Root::new(Owner::User, "init.lua"), || {
                vm.run_chunk(
                    "init.lua",
                    r#"rb.plugins.setup({ spec = { "c" } })"#,
                    Duration::from_secs(5),
                )
            })
            .unwrap_err()
            .to_string();
        assert!(late.contains("while the file loads"), "{late}");
    }

    #[test]
    fn imports_read_every_module_in_name_order_and_mix_with_inline_entries() {
        static FILES: &[(&str, &str)] = &[
            ("lua/plugins/init.lua", r#"return { "from-init" }"#),
            (
                "lua/plugins/b.lua",
                r#"return { { "b", opts = { n = 2 } }, "c" }"#,
            ),
            (
                "lua/plugins/a.lua",
                r#"return { "a", dependencies = { { "dep", opts = { x = 1 } } } }"#,
            ),
            ("lua/plugins/nested.lua", r#"return { import = "more" }"#),
            ("lua/more.lua", r#"return "deep""#),
            ("lua/empty.lua", "local x = 1"),
        ];
        let with_files = || {
            let vm = vm();
            crate::runtime_path::set_module_roots(
                vm.lua(),
                vec![ModuleRoot::new(PluginRoot::embedded(FILES), "user")],
            )
            .unwrap();
            vm
        };
        let main = with_files();
        run(
            &main,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = { "first", { import = "plugins" }, "last" } })"#,
        )
        .unwrap();
        let names: Vec<String> = SpecApi::of(main.lua())
            .fragments()
            .into_iter()
            .map(|f| f.name)
            .collect();
        // By module name, as lazy.nvim sorts them: `plugins` (its init.lua)
        // before `plugins.a`.
        assert_eq!(
            names,
            ["first", "from-init", "dep", "a", "b", "c", "deep", "last"]
        );
        let a = SpecApi::of(main.lua())
            .merged()
            .into_iter()
            .find(|s| s.name == "a")
            .unwrap();
        assert_eq!(a.dependencies, ["dep"]);
        assert_eq!(a.sources, ["module plugins.a"]);

        let shorthand = with_files();
        run(&shorthand, SpecLayer::User, r#"rb.plugins.setup("more")"#).unwrap();
        assert_eq!(SpecApi::of(shorthand.lua()).fragments()[0].name, "deep");

        let missing = with_files();
        let message = error(&missing, r#"rb.plugins.setup("absent")"#);
        assert!(message.contains("no lua/absent.lua"), "{message}");
        let message = error(&missing, r#"rb.plugins.setup("empty")"#);
        assert!(message.contains("returns a spec"), "{message}");
    }

    #[test]
    fn a_project_import_reads_only_the_trusted_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".rustbucket");
        std::fs::create_dir_all(dir.join("lua/plugins")).unwrap();
        let trusted = dir.join("lua/plugins/a.lua");
        std::fs::write(&trusted, r#"return "changed-on-disk""#).unwrap();
        std::fs::write(dir.join("lua/plugins/new.lua"), r#"return "unseen""#).unwrap();
        let approved: crate::runtime_path::ApprovedSources = std::sync::Arc::new(
            [(trusted, br#"return "trusted""#.to_vec())]
                .into_iter()
                .collect(),
        );
        let vm = vm();
        let mut root = ModuleRoot::new(PluginRoot::Config(dir), "project");
        root.approved = Some(approved);
        crate::runtime_path::set_module_roots(vm.lua(), vec![root]).unwrap();
        run(&vm, SpecLayer::Project, r#"rb.plugins.setup("plugins")"#).unwrap();
        let names: Vec<String> = SpecApi::of(vm.lua())
            .fragments()
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["trusted"]);
    }

    #[test]
    fn enabled_and_cond_take_functions_of_the_plugin() {
        let vm = vm();
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = {
                 { "a", cond = function(p) return p.name == "a" end },
                 { "b", enabled = function(p) return p.name == "a" end },
                 { "c", cond = false },
                 "d",
               } })"#,
        )
        .unwrap();
        let merged = SpecApi::of(vm.lua()).merged();
        let lua = vm.lua();
        let decided: Vec<(bool, Option<&str>)> = merged
            .iter()
            .map(|spec| {
                let plugin = lua.create_table().unwrap();
                plugin.set("name", spec.name.as_str()).unwrap();
                spec.enabled(lua, &plugin).unwrap()
            })
            .collect();
        assert_eq!(
            decided,
            [
                (true, None),
                (false, Some("enabled")),
                (false, Some("cond")),
                (true, None)
            ]
        );
    }

    #[test]
    fn opts_tables_merge_and_functions_edit_or_replace_with_schema_checks() {
        let vm = vm();
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = {
                 { "a", opts = { n = 2, tags = { "x" } } },
                 { "a", opts = function(plugin, opts) opts.n = opts.n + 1 end },
                 { "a", opts = { name = 5 } },
                 { "a", opts = function(plugin, opts)
                     return { n = opts.n * 10, name = plugin.name } end },
               } })"#,
        )
        .unwrap();
        let spec = SpecApi::of(vm.lua()).merged().remove(0);
        let mut errors = Vec::new();
        let specs: BTreeMap<String, OptionSpec> = [
            ("n", serde_json::json!({ "type": "integer", "default": 1 })),
            ("tags", serde_json::json!({ "type": "list" })),
            ("name", serde_json::json!({ "type": "string" })),
        ]
        .into_iter()
        .map(|(key, value)| {
            (
                key.to_string(),
                OptionSpec::parse(key, &value, key, &mut errors).unwrap(),
            )
        })
        .collect();
        let plugin = vm.lua().create_table().unwrap();
        plugin.set("name", "a").unwrap();
        let mut problems = Vec::new();
        let base: Map<String, Json> = [("n".to_string(), Json::from(1))].into_iter().collect();
        let all = spec
            .final_opts(vm.lua(), &plugin, &specs, base, &mut problems)
            .unwrap();
        assert_eq!(
            Json::Object(all),
            serde_json::json!({ "n": 30, "name": "a" })
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].key, "name");

        // A returned table starts from the manifest defaults: a key it
        // leaves out is back to its default, and one the schema refuses
        // keeps what it had.
        let second = tests_vm();
        run(
            &second,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = {
                 { "a", opts = { n = 5, name = "kept" } },
                 { "a", opts = function() return { name = 7 } end },
               } })"#,
        )
        .unwrap();
        let spec = SpecApi::of(second.lua()).merged().remove(0);
        let mut problems = Vec::new();
        let all = spec
            .final_opts(
                second.lua(),
                &second.lua().create_table().unwrap(),
                &specs,
                Map::new(),
                &mut problems,
            )
            .unwrap();
        assert_eq!(
            Json::Object(all),
            serde_json::json!({ "n": 1, "name": "kept" })
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
    }

    #[test]
    fn a_plugin_with_no_schema_gets_nested_tables_and_functions_as_given_in_every_vm() {
        let source = r#"rb.plugins.setup({ spec = {
             { "obsidian",
               opts = {
                 workspaces = { { name = "notes", path = "/n" } },
                 note_id_func = function(title) return "id-" .. title end,
                 templates = { folder = "t", substitutions = { shout = function(s) return s:upper() end } },
               } },
             { "obsidian", opts = function(plugin, opts)
                 opts.templates.substitutions.twice = function(s) return s .. s end
                 opts.templates.date_format = "%Y"
               end },
           } })"#;
        for _ in 0..2 {
            let vm = tests_vm();
            run(&vm, SpecLayer::User, source).unwrap();
            let spec = SpecApi::of(vm.lua()).merged().remove(0);
            let plugin = vm.lua().create_table().unwrap();
            let mut problems = Vec::new();
            let all = spec
                .final_opts(
                    vm.lua(),
                    &plugin,
                    &BTreeMap::new(),
                    Map::new(),
                    &mut problems,
                )
                .unwrap();
            assert!(problems.is_empty(), "{problems:?}");
            let Value::Table(opts) =
                crate::opt_value::opts_to_lua(vm.lua(), &Json::Object(all.clone())).unwrap()
            else {
                panic!("a table")
            };
            let id: Function = opts.get("note_id_func").unwrap();
            assert_eq!(id.call::<String>("x").unwrap(), "id-x");
            let templates: Table = opts.get("templates").unwrap();
            assert_eq!(templates.get::<String>("folder").unwrap(), "t");
            assert_eq!(templates.get::<String>("date_format").unwrap(), "%Y");
            let subs: Table = templates.get("substitutions").unwrap();
            let shout: Function = subs.get("shout").unwrap();
            assert_eq!(shout.call::<String>("a").unwrap(), "A");
            let twice: Function = subs.get("twice").unwrap();
            assert_eq!(twice.call::<String>("a").unwrap(), "aa");
            let workspaces: Table = opts.get("workspaces").unwrap();
            let first: Table = workspaces.get(1).unwrap();
            assert_eq!(first.get::<String>("path").unwrap(), "/n");
            // What goes to a client has no function and says where they are.
            let (public, paths) = crate::plugin_options::public_split(&BTreeMap::new(), &all);
            assert!(!serde_json::to_string(&public).unwrap().contains("rb_fn"));
            assert_eq!(
                paths,
                [
                    "note_id_func",
                    "templates.substitutions.shout",
                    "templates.substitutions.twice"
                ]
            );
            assert_eq!(public["templates"]["folder"], "t");
        }
    }

    #[test]
    fn a_wrong_type_in_a_spec_is_an_error_at_the_call_and_an_unknown_key_a_warning() {
        let vm = tests_vm();
        let mut errors = Vec::new();
        let specs: BTreeMap<String, OptionSpec> = [
            ("n", serde_json::json!({ "type": "integer", "default": 1 })),
            (
                "t",
                serde_json::json!({ "type": "table", "fields": {
                    "f": { "type": "function" },
                    "s": { "type": "string", "default": "d" } } }),
            ),
        ]
        .into_iter()
        .map(|(key, value)| {
            (
                key.to_string(),
                OptionSpec::parse(key, &value, key, &mut errors).unwrap(),
            )
        })
        .collect();
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = {
                 { "a", opts = { n = "many", t = { f = function() end, s = 3 }, extra = 1 } },
               } })"#,
        )
        .unwrap();
        let spec = SpecApi::of(vm.lua()).merged().remove(0);
        assert!(
            spec.opts[0].1.starts_with("init.lua:"),
            "{}",
            spec.opts[0].1
        );
        let mut problems = Vec::new();
        let all = spec
            .final_opts(
                vm.lua(),
                &vm.lua().create_table().unwrap(),
                &specs,
                crate::plugin_options::defaults_of(&specs),
                &mut problems,
            )
            .unwrap();
        assert_eq!(all["n"], 1, "the key falls back");
        assert_eq!(all["t"]["s"], "d");
        assert!(crate::plugin_options::is_fn(&all["t"]["f"]));
        assert_eq!(all["extra"], 1, "an unknown key is passed on");
        let error = |key: &str| problems.iter().find(|p| p.key == key && p.error);
        assert!(error("n").unwrap().message.contains("expected an integer"));
        assert!(error("t").unwrap().message.contains("t.s"));
        let warning = problems.iter().find(|p| p.key == "extra").unwrap();
        assert!(!warning.error);
        assert!(warning.layer.starts_with("init.lua:"), "{}", warning.layer);
    }

    #[test]
    fn each_function_runs_as_the_layer_whose_fragment_holds_it() {
        let vm = vm();
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = { { "a", opts = function() user_fn_ran = true end } } })"#,
        )
        .unwrap();
        run(
            &vm,
            SpecLayer::Project,
            r#"rb.plugins.setup({ spec = { { "a", config = function() end, init = function() end } } })"#,
        )
        .unwrap();
        let spec = SpecApi::of(vm.lua()).merged().remove(0);
        assert_eq!(spec.opts[0].0, SpecLayer::User);
        assert_eq!(spec.config.as_ref().unwrap().0, SpecLayer::Project);
        assert_eq!(spec.init.as_ref().unwrap().0, SpecLayer::Project);
        // The user's opts function runs as the user, though the project
        // wrote the plugin's other fields.
        let owner = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen = owner.clone();
        vm.lua()
            .globals()
            .set(
                "who",
                vm.lua()
                    .create_function(move |lua, ()| {
                        *seen.lock().unwrap() = crate::attribution::current_root(lua).owner.key();
                        Ok(())
                    })
                    .unwrap(),
            )
            .unwrap();
        run(
            &vm,
            SpecLayer::ProjectLocal,
            r#"rb.plugins.setup({ spec = { { "b", opts = function() who() end } } })"#,
        )
        .unwrap();
        let b = SpecApi::of(vm.lua()).merged().remove(1);
        let plugin = vm.lua().create_table().unwrap();
        b.final_opts(
            vm.lua(),
            &plugin,
            &BTreeMap::new(),
            Map::new(),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(*owner.lock().unwrap(), "project");

        // `enabled` and `cond` likewise: the user's function runs as the
        // user although the project names the plugin after it.
        let vm = self::vm();
        let seen = owner.clone();
        vm.lua()
            .globals()
            .set(
                "who",
                vm.lua()
                    .create_function(move |lua, ()| {
                        *seen.lock().unwrap() = crate::attribution::current_root(lua).owner.key();
                        Ok(())
                    })
                    .unwrap(),
            )
            .unwrap();
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = { { "c", enabled = function() who() return true end } } })"#,
        )
        .unwrap();
        run(
            &vm,
            SpecLayer::Project,
            r#"rb.plugins.setup({ spec = { { "c", opts = { x = 1 } }, { "d", cond = function() who() return true end } } })"#,
        )
        .unwrap();
        let merged = SpecApi::of(vm.lua()).merged();
        let by_name = |name: &str| merged.iter().find(|spec| spec.name == name).unwrap();
        let (c, d) = (by_name("c"), by_name("d"));
        assert_eq!(c.enabled.as_ref().unwrap().0, SpecLayer::User);
        assert_eq!(d.cond.as_ref().unwrap().0, SpecLayer::Project);
        // Called from a project root, as a loader that folds the merged
        // spec would: the function's own layer wins.
        let plugin = vm.lua().create_table().unwrap();
        let as_project = |spec: &PluginSpec| {
            crate::attribution::with_root(
                vm.lua(),
                crate::Root::new(SpecLayer::Project.owner(), "project"),
                || spec.enabled(vm.lua(), &plugin),
            )
            .unwrap()
        };
        assert_eq!(as_project(c), (true, None));
        assert_eq!(*owner.lock().unwrap(), "user");
        assert_eq!(as_project(d), (true, None));
        assert_eq!(*owner.lock().unwrap(), "project");
    }

    #[test]
    fn config_is_one_function_and_the_per_vm_table_is_an_error_naming_it() {
        let vm = vm();
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = { { "a", config = function() end } } })"#,
        )
        .unwrap();
        assert!(SpecApi::of(vm.lua()).merged()[0].config.is_some());
        let fresh = tests_vm();
        let error = run(
            &fresh,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = { { "b", config = { ui = function() end } } } })"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("config is one function(plugin, opts)") && error.contains("rb.vm.kind"),
            "{error}"
        );
    }

    #[test]
    fn a_runtime_component_in_the_spec_is_left_out_with_an_error_and_the_rest_stands() {
        let vm = vm();
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = {
                 { "todo", enabled = false },
                 "usage-status",
                 { "git", dependencies = { "ui", "dictation" } },
               } })"#,
        )
        .unwrap();
        let api = SpecApi::of(vm.lua());
        let merged = api.merged();
        let names: Vec<&str> = merged.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["git"]);
        assert_eq!(
            merged[0].dependencies,
            ["dictation"],
            "a runtime dependency always loads first"
        );
        let problems: Vec<String> = api.take_problems().into_iter().map(|p| p.message).collect();
        assert_eq!(
            problems,
            [
                "todo is part of the runtime: set rb.opt.todo.enabled = false",
                "usage-status is part of the runtime: set rb.opt.usage_status.enabled = false",
            ]
        );
        assert!(api.take_problems().is_empty(), "taken once");
    }

    #[test]
    fn a_plugin_that_replaces_a_component_may_be_named_and_ui_default_names_rb_opt_ui() {
        let vm = vm();
        SpecApi::of(vm.lua()).add_found(["todo".to_string()]);
        run(
            &vm,
            SpecLayer::User,
            r#"rb.plugins.setup({ spec = {
                 { "todo", opts = { mine = true } },
                 "ui-default",
                 { "usage-status", dir = "~/my/usage-status" },
               } })"#,
        )
        .unwrap();
        let api = SpecApi::of(vm.lua());
        let names: Vec<String> = api.merged().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["todo", "usage-status"]);
        let problems: Vec<String> = api.take_problems().into_iter().map(|p| p.message).collect();
        assert_eq!(
            problems,
            ["ui-default is the runtime's ui: configure it with rb.opt.ui"]
        );
    }
}
