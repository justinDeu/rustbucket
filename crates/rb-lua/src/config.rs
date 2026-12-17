//! The typed options of `rb.opt`. Hosts register each option with its
//! defaults and a validator, then [`ConfigCollector::install`] them as the live
//! `rb.opt` of a VM that runs the config files as code. An assignment, to an
//! object or to a field of one, is validated at once and recorded as a patch
//! with its origin, and the host applies the patches of the options it owns.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use mlua::{Function, Lua, MetaMethod, UserData, UserDataMethods, Value};
use rb_schema::config::{ConfigAuthority, ConfigOrigin, ConfigPatch, patched};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value as Json;

use crate::plugin_options::OptionSpec;

type Validator = Arc<dyn Fn(&Json, &ConfigOrigin) -> Result<(), String> + Send + Sync>;
struct OptionObject {
    value: Json,
    validate: Validator,
    /// The spec that declares this option, when it has one instead of a
    /// serde type: its defaults are the value's baseline, its check runs at
    /// each assignment, and a function value is the parked marker.
    spec: Option<Arc<OptionSpec>>,
}
#[derive(Default)]
struct State {
    options: BTreeMap<String, OptionObject>,
    patches: Vec<ConfigPatch>,
    /// Every patch that landed, oldest first. `take` leaves it: it answers
    /// where a value came from ([`LiveOptions::history`]).
    history: Vec<ConfigPatch>,
    /// Warnings the assignments made, each naming its path, oldest first.
    warnings: Vec<ConfigWarning>,
    /// Whether the files are loading: a write outside that window raises.
    collecting: bool,
    /// How many patches have landed. A caller that caches what an option
    /// turned into (the UI's surface results) compares this counter instead
    /// of hashing the value back on every call.
    patch_count: u64,
    /// Options that are gone, with the message that names what replaced them.
    removed: BTreeMap<String, String>,
}

/// What an assignment set that the option did not take as given (a key the
/// schema does not declare), with the origin of the file that wrote it.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigWarning {
    pub message: String,
    pub origin: ConfigOrigin,
}

/// The origin of a write to the live `rb.opt`: the owner of the code that
/// assigns, and the `file:line` of the assignment.
fn caller_origin(lua: &Lua) -> ConfigOrigin {
    use crate::attribution::{Owner, caller_location, current_root, effective};
    let owner = effective(lua).owner;
    let source = caller_location(lua).unwrap_or_else(|| current_root(lua).label);
    ConfigOrigin {
        authority: match &owner {
            Owner::Host => ConfigAuthority::Host,
            Owner::User => ConfigAuthority::User,
            Owner::Project => ConfigAuthority::Project,
            Owner::Plugin(name) => ConfigAuthority::Plugin(name.clone()),
        },
        layer: owner.key(),
        source,
    }
}

#[derive(Clone)]
struct Node {
    path: String,
    state: Arc<Mutex<State>>,
}
fn error(message: impl ToString) -> mlua::Error {
    mlua::Error::RuntimeError(format!("configuration: {}", message.to_string()))
}
/// An error raised at the assignment or read in the calling file, so it
/// reads `file:line: configuration: ...` as `error()` in Lua does.
fn error_at(lua: &Lua, message: impl ToString) -> mlua::Error {
    match crate::attribution::caller_location(lua) {
        Some(at) => {
            mlua::Error::RuntimeError(format!("{at}: configuration: {}", message.to_string()))
        }
        None => error(message),
    }
}
impl Node {
    fn child(&self, key: &str) -> String {
        if self.path.is_empty() {
            key.into()
        } else {
            format!("{}.{key}", self.path)
        }
    }

    /// The registered option that holds `path`, and the keys inside it.
    fn owner_of<'a>(
        state: &'a State,
        path: &str,
    ) -> Option<(&'a String, &'a OptionObject, Vec<String>)> {
        state.options.iter().find_map(|(root, object)| {
            if path == root {
                return Some((root, object, Vec::new()));
            }
            let rest = path.strip_prefix(root.as_str())?.strip_prefix('.')?;
            Some((root, object, rest.split('.').map(str::to_string).collect()))
        })
    }
}

/// The value at `inside` in `value`, or null.
fn at<'a>(value: &'a Json, inside: &[String]) -> &'a Json {
    inside
        .iter()
        .fold(value, |value, part| value.get(part).unwrap_or(&Json::Null))
}

impl UserData for Node {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, node, key: String| {
            let path = node.child(&key);
            let state = node.state.lock().unwrap();
            if let Some(message) = state.removed.get(&path) {
                return Err(error_at(lua, message));
            }
            // An object, or a field of one, is a node that reads and takes
            // assignments in place (`rb.opt.compaction.threshold = 0.8`). A
            // scalar option (`rb.opt.ui.enabled`) reads as its value.
            if let Some((_, object, inside)) = Node::owner_of(&state, &path) {
                let value = at(&object.value, &inside);
                if value.is_object() {
                    return lua
                        .create_userdata(Node {
                            path,
                            state: node.state.clone(),
                        })
                        .map(Value::UserData);
                }
                // A function a spec-declared option holds reads back as the
                // function the assignment parked, not as its marker.
                if object.spec.is_some()
                    && let Some(marker) = value.as_str()
                    && let Some(function) = take_function(lua, marker)
                {
                    return Ok(Value::Function(function));
                }
                return crate::json::to_lua(lua, value);
            }
            if state
                .options
                .keys()
                .any(|p| p.starts_with(&format!("{path}.")))
            {
                return lua
                    .create_userdata(Node {
                        path,
                        state: node.state.clone(),
                    })
                    .map(Value::UserData);
            }
            Err(error_at(lua, format!("unknown option {path}")))
        });
        // `pairs(rb.opt.mcp)` walks a copy of the object.
        methods.add_meta_method(MetaMethod::Pairs, |lua, node, ()| {
            let state = node.state.lock().unwrap();
            let Some((_, object, inside)) = Node::owner_of(&state, &node.path) else {
                return Err(error_at(lua, format!("{} holds no fields", node.path)));
            };
            let table = crate::json::to_lua(lua, at(&object.value, &inside))?;
            let next: Function = lua.globals().get("next")?;
            Ok((next, table, Value::Nil))
        });
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |lua, node, (key, value): (String, Value)| {
                let path = node.child(&key);
                let origin = caller_origin(lua);
                let mut state = node.state.lock().unwrap();
                if let Some(message) = state.removed.get(&path) {
                    return Err(error_at(lua, message));
                }
                if !state.collecting {
                    return Err(error_at(
                        lua,
                        "rb.opt is set while the files load; the options are applied by now",
                    ));
                }
                // A field of an object is a patch at its place in the object.
                let Some((root, _, inside)) = Node::owner_of(&state, &path)
                    .map(|(root, _, inside)| (root.clone(), (), inside))
                else {
                    return Err(error_at(lua, format!("unknown option {path}")));
                };
                // An option a spec declares takes a function wherever a value
                // stands, parked as a marker ([`stash_functions`]).
                let spec = state.options.get(&root).expect("found above").spec.clone();
                let value = if spec.is_some() || root == "permissions" {
                    stash_functions(lua, value, 0)?
                } else {
                    value
                };
                let patch = crate::json::from_lua(&value)?;
                assign(&mut state, &root, &inside, patch, origin).map_err(|e| error_at(lua, e))
            },
        );
    }
}

/// Patch the option `root` at `inside` with `patch`, as `origin`: validated
/// against the option as it is, applied, and recorded. Nothing changes on an
/// error.
fn assign(
    state: &mut State,
    root: &str,
    inside: &[String],
    patch: Json,
    origin: ConfigOrigin,
) -> Result<(), String> {
    let (value, patch, found) = candidate(state, root, inside, patch, &origin)?;
    state
        .options
        .get_mut(root)
        .expect("a registered option")
        .value = value;
    state.warnings.extend(found);
    state.patch_count = state.patch_count.wrapping_add(1);
    let patch = ConfigPatch {
        path: root.to_string(),
        value: patch,
        origin,
    };
    state.history.push(patch.clone());
    state.patches.push(patch);
    Ok(())
}

/// What the option `root` would hold with `patch` at `inside`, checked, the
/// patch as it is recorded, and the warnings the check made. Nothing
/// changes.
fn candidate(
    state: &State,
    root: &str,
    inside: &[String],
    mut patch: Json,
    origin: &ConfigOrigin,
) -> Result<(Json, Json, Vec<ConfigWarning>), String> {
    for part in inside.iter().rev() {
        patch = Json::Object([(part.clone(), patch)].into_iter().collect());
    }
    let object = state.options.get(root).expect("a registered option");
    normalize_empty_lists(&object.value, &mut patch);
    // The patch is recorded as written; the value the files read back keeps
    // the names a project cannot remove.
    let mut applied = patch.clone();
    if root == "permissions" && origin.authority != ConfigAuthority::User {
        keep_protected_names(&object.value, &mut applied);
        keep_read_deny_globs(&object.value, &mut applied);
    }
    if let Some(spec) = &object.spec {
        let candidate = patched(&object.value, &applied);
        let mut warnings = Vec::new();
        let checked = spec.check_option(&candidate, root, &mut warnings)?;
        let found = warnings
            .into_iter()
            .map(|message| ConfigWarning {
                message,
                origin: origin.clone(),
            })
            .collect();
        return Ok((checked, patch, found));
    }
    if inside.is_empty() && object.value.is_object() && !patch.is_object() {
        return Err("option assignment must be an object".into());
    }
    let candidate = if root == "mcp" {
        rb_schema::config_mcp::patched(&object.value, &applied)
    } else {
        patched(&object.value, &applied)
    };
    (object.validate)(&candidate, origin)?;
    Ok((candidate, patch, Vec::new()))
}

/// Prefix of the string that stands for a function in a recorded patch.
const FUNCTION_MARKER: &str = "function:";

/// Whether `value` is the marker of a parked function, the form
/// [`stash_functions`] writes for a function an option holds. A spec accepts
/// it wherever a value stands ([`OptionSpec::check_option`]).
pub fn is_function_marker(value: &Json) -> bool {
    value.as_str().is_some_and(is_function_marker_str)
}

/// Whether `text` is the marker of a parked function, the string form of
/// [`is_function_marker`]: what a nested field of a folded option reads as.
pub fn is_function_marker_str(text: &str) -> bool {
    text.strip_prefix(FUNCTION_MARKER)
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

#[derive(Default)]
struct FunctionStash(Vec<mlua::RegistryKey>);

/// Options are JSON, and a callback has no JSON form. A function written
/// into an option that takes one is parked in the VM and its place in the
/// patch holds the marker `function:<n>`, which [`take_function`] turns back
/// into the function. A table with no function inside is returned as it is.
fn stash_functions(lua: &Lua, value: Value, depth: usize) -> mlua::Result<Value> {
    match value {
        Value::Function(function) => {
            let key = lua.create_registry_value(function)?;
            let mut stash = lua.remove_app_data::<FunctionStash>().unwrap_or_default();
            stash.0.push(key);
            let marker = format!("{FUNCTION_MARKER}{}", stash.0.len() - 1);
            lua.set_app_data(stash);
            Ok(Value::String(lua.create_string(&marker)?))
        }
        Value::Table(table) if depth < 8 => {
            let mut changed = Vec::new();
            for pair in table.pairs::<Value, Value>() {
                let (key, field) = pair?;
                if contains_function(&field, depth + 1) {
                    changed.push((key, stash_functions(lua, field, depth + 1)?));
                }
            }
            if changed.is_empty() {
                return Ok(Value::Table(table));
            }
            let copy = lua.create_table()?;
            for pair in table.pairs::<Value, Value>() {
                let (key, field) = pair?;
                copy.raw_set(key, field)?;
            }
            for (key, field) in changed {
                copy.raw_set(key, field)?;
            }
            copy.set_metatable(table.metatable())?;
            Ok(Value::Table(copy))
        }
        other => Ok(other),
    }
}

fn contains_function(value: &Value, depth: usize) -> bool {
    match value {
        Value::Function(_) => true,
        Value::Table(table) if depth < 8 => table
            .pairs::<Value, Value>()
            .flatten()
            .any(|(_, field)| contains_function(&field, depth + 1)),
        _ => false,
    }
}

/// The function a patch holds under `marker`, if the marker is one this VM
/// made.
pub fn take_function(lua: &Lua, marker: &str) -> Option<Function> {
    let index: usize = marker.strip_prefix(FUNCTION_MARKER)?.parse().ok()?;
    let stash = lua.app_data_ref::<FunctionStash>()?;
    lua.registry_value(stash.0.get(index)?).ok()
}

/// A project or plugin can add to `permissions.read_deny` but not remove,
/// the same rule as `permissions.protected`: its list joins the globs
/// already there.
fn keep_read_deny_globs(current: &Json, patch: &mut Json) {
    let (Some(Json::Array(have)), Some(Json::Array(new))) = (
        current.get("read_deny"),
        patch.get_mut("read_deny").map(|v| &mut *v),
    ) else {
        return;
    };
    for glob in have {
        if !new.contains(glob) {
            new.push(glob.clone());
        }
    }
}

/// A project or plugin can add to `permissions.protected` but not remove: its
/// list joins the names already there.
fn keep_protected_names(current: &Json, patch: &mut Json) {
    let (Some(Json::Array(have)), Some(Json::Array(new))) = (
        current.get("protected"),
        patch.get_mut("protected").map(|v| &mut *v),
    ) else {
        return;
    };
    for name in have {
        if !new.contains(name) {
            new.push(name.clone());
        }
    }
}

fn normalize_empty_lists(current: &Json, patch: &mut Json) {
    if current.is_array() && patch.as_object().is_some_and(|o| o.is_empty()) {
        *patch = Json::Array(Vec::new());
    } else if let (Some(current), Some(patch)) = (current.as_object(), patch.as_object_mut()) {
        for (key, value) in patch {
            if let Some(before) = current.get(key) {
                normalize_empty_lists(before, value);
            }
        }
    }
}

/// `path` as an option of this state: its shape, and no overlap with an
/// option already registered.
fn admit(state: &State, path: &str) -> Result<(), String> {
    if path.is_empty()
        || path
            .split('.')
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    {
        return Err("invalid option path".into());
    }
    if state.options.keys().any(|p| {
        p == path || p.starts_with(&format!("{path}.")) || path.starts_with(&format!("{p}."))
    }) {
        return Err(format!("duplicate or overlapping option {path}"));
    }
    Ok(())
}

/// A single collection transaction. Discard it on an error; no host state has
/// been changed. Register every object before calling `collect`.
#[derive(Default)]
pub struct ConfigCollector {
    state: Arc<Mutex<State>>,
}
impl ConfigCollector {
    /// Register strict serde data types (`deny_unknown_fields`) and a semantic
    /// validator. Defaults are supplied by the owning consumer, not duplicated.
    pub fn register<T, F>(&mut self, path: &str, defaults: T, validate: F) -> Result<(), String>
    where
        T: Serialize + DeserializeOwned + 'static,
        F: Fn(&T) -> Result<(), String> + Send + Sync + 'static,
    {
        self.register_with_origin(path, defaults, move |value, _| validate(value))
    }

    /// Register an option a spec declares, in the plugin option format: the
    /// spec's defaults are the option's baseline, a value of the wrong type
    /// is an error naming its path, a key the spec does not declare is a
    /// warning ([`ConfigWarning`]) and is dropped, and a function value is
    /// kept as the marker the setter parks the function under. The UI's
    /// surface options (`rb.opt.ui.<surface>`) come this way.
    pub fn register_spec(&mut self, path: &str, spec: OptionSpec) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        admit(&state, path)?;
        let value = spec
            .default_value()
            .unwrap_or(Json::Object(Default::default()));
        let spec = Arc::new(spec);
        let check = spec.clone();
        let validator: Validator = Arc::new(move |value, _| {
            let mut warnings = Vec::new();
            check
                .check_option(value, &check.key, &mut warnings)
                .map(|_| ())
        });
        validator(
            &value,
            &ConfigOrigin {
                authority: ConfigAuthority::Host,
                layer: "defaults".into(),
                source: "host".into(),
            },
        )?;
        state.options.insert(
            path.into(),
            OptionObject {
                value,
                validate: validator,
                spec: Some(spec),
            },
        );
        Ok(())
    }

    /// Pure validation only: no host mutations. The original authority is
    /// supplied for permission and plugin grant checks, never promoted to user.
    pub fn register_with_origin<T, F>(
        &mut self,
        path: &str,
        defaults: T,
        validate: F,
    ) -> Result<(), String>
    where
        T: Serialize + DeserializeOwned + 'static,
        F: Fn(&T, &ConfigOrigin) -> Result<(), String> + Send + Sync + 'static,
    {
        let mut state = self.state.lock().unwrap();
        admit(&state, path)?;
        let validator: Validator = Arc::new(move |value, origin| {
            let typed: T = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
            validate(&typed, origin)
        });
        let value = serde_json::to_value(defaults).map_err(|e| e.to_string())?;
        validator(
            &value,
            &ConfigOrigin {
                authority: ConfigAuthority::Host,
                layer: "defaults".into(),
                source: "host".into(),
            },
        )?;
        state.options.insert(
            path.into(),
            OptionObject {
                value,
                validate: validator,
                spec: None,
            },
        );
        Ok(())
    }

    /// Every option's value as registered, by path.
    pub fn defaults(&self) -> BTreeMap<String, Json> {
        let state = self.state.lock().unwrap();
        state
            .options
            .iter()
            .map(|(k, v)| (k.clone(), v.value.clone()))
            .collect()
    }

    /// Make `path` an option that is gone: reading or assigning it raises
    /// `message`, which names what replaced it.
    pub fn remove(&mut self, path: &str, message: &str) {
        self.state
            .lock()
            .unwrap()
            .removed
            .insert(path.into(), message.into());
    }

    /// Install the options as `rb.opt` of a VM that runs the config files as
    /// code. A write is accepted while the host keeps the options open
    /// ([`LiveOptions::set_open`]) and its origin is the caller's.
    pub fn install(self, lua: &Lua) -> mlua::Result<LiveOptions> {
        self.state.lock().unwrap().collecting = true;
        let rb = crate::rb_table(lua)?;
        rb.raw_set(
            "opt",
            lua.create_userdata(Node {
                path: String::new(),
                state: self.state.clone(),
            })?,
        )?;
        // `rb.config` is gone. Any access raises and names what replaced it.
        let config = lua.create_table()?;
        let meta = lua.create_table()?;
        meta.set(
            "__index",
            lua.create_function(|_, (_, key): (Value, Value)| -> mlua::Result<Value> {
                let key = match key {
                    Value::String(key) => key.to_string_lossy().to_string(),
                    _ => "?".to_string(),
                };
                Err(mlua::Error::RuntimeError(match key.as_str() {
                    "unset" => "rb.config.unset is removed: use rb.json.null".to_string(),
                    "array" => "rb.config.array is removed: use rb.json.array".to_string(),
                    "on" => "rb.config.on is removed: every VM runs the config files top to \
                             bottom, so write the code at the top level. For code of one VM, \
                             test rb.vm.kind; for code that needs a plugin loaded, give its \
                             spec entry a config function"
                        .to_string(),
                    other => format!(
                        "rb.config.{other} is removed: use rb.json.null, rb.json.array or a \
                         spec entry"
                    ),
                }))
            })?,
        )?;
        config.set_metatable(Some(meta))?;
        rb.raw_set("config", config)?;
        let live = LiveOptions { state: self.state };
        lua.set_app_data(live.clone());
        Ok(live)
    }
}

#[cfg(test)]
impl ConfigCollector {
    /// Run `source` as `origin` in `lua` with the options installed, and take
    /// what it set, for the tests of each domain.
    pub(crate) fn collect(
        self,
        lua: &Lua,
        source: &str,
        origin: ConfigOrigin,
    ) -> mlua::Result<CollectedConfig> {
        crate::base::install(lua)?;
        let live = self.install(lua)?;
        let owner = match &origin.authority {
            ConfigAuthority::Host => crate::Owner::Host,
            ConfigAuthority::User => crate::Owner::User,
            ConfigAuthority::Project => crate::Owner::Project,
            ConfigAuthority::Plugin(name) => crate::Owner::Plugin(name.clone()),
        };
        crate::attribution::with_root(lua, crate::Root::new(owner, origin.source), || {
            lua.load(source).exec()
        })?;
        Ok(live.take())
    }
}

/// The live `rb.opt` of a VM, as [`ConfigCollector::install`] made it.
#[derive(Clone)]
pub struct LiveOptions {
    state: Arc<Mutex<State>>,
}

impl LiveOptions {
    pub fn of(lua: &Lua) -> Option<Self> {
        lua.app_data_ref::<LiveOptions>().map(|live| live.clone())
    }

    /// Accept writes (`true`) or refuse them from now on.
    pub fn set_open(&self, open: bool) {
        self.state.lock().unwrap().collecting = open;
    }

    /// Every option's value now, by path. The patches stay.
    pub fn effective(&self) -> BTreeMap<String, Json> {
        let state = self.state.lock().unwrap();
        state
            .options
            .iter()
            .map(|(k, v)| (k.clone(), v.value.clone()))
            .collect()
    }

    /// The value of one option domain (`"ui.spinner"`), or `None` when no
    /// such domain is registered. Cheaper than [`LiveOptions::effective`]
    /// for the call sites that read one domain per call.
    pub fn option(&self, path: &str) -> Option<Json> {
        let state = self.state.lock().unwrap();
        state.options.get(path).map(|option| option.value.clone())
    }

    /// The registered default of one option domain (`"ui.spinner"`): what
    /// the domain held before any file wrote to it. Only a spec-declared
    /// option has one here; every other kind registered its baseline as a
    /// typed value with no spec to hand back, and a path no option holds
    /// answers `None`.
    pub fn option_default(&self, path: &str) -> Option<Json> {
        let state = self.state.lock().unwrap();
        state
            .options
            .get(path)
            .and_then(|option| option.spec.as_ref().and_then(|spec| spec.default_value()))
    }

    /// How many patches have landed on any option. A patch moves the value
    /// of the domain it names and nothing else, but a caller that caches
    /// what options turned into cannot watch every domain, so one counter
    /// stands for them all: any cache keyed on it is invalidated by any
    /// patch, which is safe and rare.
    pub fn patch_generation(&self) -> u64 {
        self.state.lock().unwrap().patch_count
    }

    /// Assign `value` at `path` (`"themes.default"`, `"permissions"`) as
    /// `origin`, as a file's `rb.opt.<path> = value` would: validated and
    /// recorded as a patch, or refused with nothing changed. A path no
    /// registered option holds is an error.
    pub fn assign(&self, path: &str, value: Json, origin: ConfigOrigin) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if let Some(message) = state.removed.get(path) {
            return Err(message.clone());
        }
        if !state.collecting {
            return Err(
                "rb.opt is set while the files load; the options are applied by now".into(),
            );
        }
        let Some((root, inside)) =
            Node::owner_of(&state, path).map(|(root, _, inside)| (root.clone(), inside))
        else {
            return Err(format!("unknown option {path}"));
        };
        assign(&mut state, &root, &inside, value, origin)
    }

    /// Whether `value` at `path` would be taken from `origin`, as
    /// [`LiveOptions::assign`] checks it, while the files load or after.
    /// Nothing changes.
    pub fn check(&self, path: &str, value: Json, origin: ConfigOrigin) -> Result<(), String> {
        let state = self.state.lock().unwrap();
        if let Some(message) = state.removed.get(path) {
            return Err(message.clone());
        }
        let Some((root, inside)) =
            Node::owner_of(&state, path).map(|(root, _, inside)| (root.clone(), inside))
        else {
            return Err(format!("unknown option {path}"));
        };
        candidate(&state, &root, &inside, value, &origin).map(|_| ())
    }

    /// The value at `path` (`"themes.default"`), inside a registered
    /// option. `None` when no option holds it or it holds null.
    pub fn value(&self, path: &str) -> Option<Json> {
        let state = self.state.lock().unwrap();
        let (_, object, inside) = Node::owner_of(&state, path)?;
        let value = at(&object.value, &inside);
        (!value.is_null()).then(|| value.clone())
    }

    /// Every patch that landed in this VM, oldest first, with its origin.
    pub fn history(&self) -> Vec<ConfigPatch> {
        self.state.lock().unwrap().history.clone()
    }

    /// Whether `path` names a registered option or a place inside one.
    pub fn holds(&self, path: &str) -> bool {
        Node::owner_of(&self.state.lock().unwrap(), path).is_some()
    }

    /// Whether one option domain is registered at all (`"ui.spinner"`).
    pub fn has_option(&self, path: &str) -> bool {
        self.state.lock().unwrap().options.contains_key(path)
    }

    /// One key of one option domain, without cloning the domain: the reader
    /// that wants a single value (`rb.ui.surface.opt`) does not pay for the
    /// whole table.
    pub fn option_key(&self, path: &str, key: &str) -> Option<Json> {
        self.state
            .lock()
            .unwrap()
            .options
            .get(path)?
            .value
            .get(key)
            .cloned()
    }

    /// Every option's value now, and the patches and warnings recorded since
    /// the last take, oldest first.
    pub fn take(&self) -> CollectedConfig {
        let mut state = self.state.lock().unwrap();
        CollectedConfig {
            effective: state
                .options
                .iter()
                .map(|(k, v)| (k.clone(), v.value.clone()))
                .collect(),
            patches: std::mem::take(&mut state.patches),
            warnings: std::mem::take(&mut state.warnings),
        }
    }
}

pub struct CollectedConfig {
    pub effective: BTreeMap<String, Json>,
    pub patches: Vec<ConfigPatch>,
    /// Warnings the assignments made. They are not per patch, so
    /// [`CollectedConfig::single`] carries none.
    pub warnings: Vec<ConfigWarning>,
}
impl CollectedConfig {
    /// One patch of `of`, with the values `of` holds, for a host that
    /// applies the patches one at a time.
    pub fn single(of: &CollectedConfig, patch: ConfigPatch) -> Self {
        Self {
            effective: of.effective.clone(),
            patches: vec![patch],
            warnings: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::config::TransportOptions;

    fn origin() -> ConfigOrigin {
        ConfigOrigin {
            authority: ConfigAuthority::User,
            layer: "user".into(),
            source: "init.lua".into(),
        }
    }
    fn collector() -> ConfigCollector {
        let mut c = ConfigCollector::default();
        c.register(
            "transport",
            TransportOptions {
                max_retries: 3,
                max_retry_delay_secs: None,
                stream_idle_timeout_secs: 90,
            },
            |_| Ok(()),
        )
        .unwrap();
        c
    }

    #[test]
    fn live_options_record_the_callers_origin_and_name_removed_options() {
        use crate::attribution::{Owner, Root};
        let vm = crate::Vm::new(crate::VmOptions::default()).unwrap();
        crate::base::install(vm.lua()).unwrap();
        let mut c = collector();
        c.remove("plugins", "rb.opt.plugins is removed: use rb.plugins.setup");
        let live = c.install(vm.lua()).unwrap();
        let run = |owner: Owner, source: &str| {
            vm.with_root(Root::new(owner, "init.lua"), || {
                vm.run_chunk("init.lua", source, std::time::Duration::from_secs(5))
            })
        };
        run(
            Owner::User,
            "rb.opt.transport = { max_retries = 7 }; assert(rb.opt.transport.max_retries == 7)",
        )
        .unwrap();
        let error = run(Owner::User, "rb.opt.plugins = {}")
            .unwrap_err()
            .to_string();
        assert!(error.contains("rb.plugins.setup"), "{error}");
        let error = run(Owner::User, "rb.config.on('ui', function() end)")
            .unwrap_err()
            .to_string();
        assert!(error.contains("rb.config.on is removed"), "{error}");
        // A value that is wrong on its face raises at the assignment, with
        // the file and line, and records nothing.
        let error = run(
            Owner::User,
            "local x = 1\nrb.opt.transport = { typo = true }",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("init.lua:2"), "{error}");
        let taken = live.take();
        assert_eq!(taken.patches.len(), 1);
        assert_eq!(taken.patches[0].origin.authority, ConfigAuthority::User);
        assert_eq!(
            taken.patches[0].origin.source, "init.lua:1",
            "the file and line of the assignment"
        );
        assert_eq!(taken.effective["transport"]["max_retries"], 7);
        assert!(live.take().patches.is_empty(), "a take drains the patches");
        live.set_open(false);
        let error = run(Owner::User, "rb.opt.transport = { max_retries = 1 }")
            .unwrap_err()
            .to_string();
        assert!(error.contains("applied by now"), "{error}");
        for (old, new) in [
            ("rb.config.unset", "rb.json.null"),
            ("rb.config.array({})", "rb.json.array"),
        ] {
            let error = run(Owner::User, &format!("local _ = {old}"))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("is removed") && error.contains(new),
                "{error}"
            );
        }
    }

    #[test]
    fn live_options_take_field_assignments_and_walk_with_pairs() -> mlua::Result<()> {
        let lua = Lua::new();
        crate::base::install(&lua)?;
        let live = collector().install(&lua)?;
        lua.load(
            r#"
            assert(rb.opt.transport.max_retries == 3)
            rb.opt.transport.max_retries = 9
            assert(rb.opt.transport.max_retries == 9)
            assert(rb.opt.transport.stream_idle_timeout_secs == 90)
            local seen = 0
            for k, v in pairs(rb.opt.transport) do seen = seen + 1 end
            assert(seen == 3)
            rb.opt.transport = { stream_idle_timeout_secs = 5 }
            assert(rb.opt.transport.max_retries == 9)
            assert(not pcall(function() rb.opt.transport.typo = 1 end))
            assert(not pcall(function() rb.opt.transport.max_retries = 'x' end))
            assert(not pcall(function() rb.opt.transport = 4 end))
            assert(not pcall(function() rb.opt.nothing.x = 1 end))
            assert(rb.opt.transport.max_retries == 9)
        "#,
        )
        .exec()?;
        let taken = live.take();
        assert_eq!(taken.patches.len(), 2);
        assert_eq!(taken.patches[0].path, "transport");
        assert_eq!(
            taken.patches[0].value,
            serde_json::json!({"max_retries": 9})
        );
        assert_eq!(taken.effective["transport"]["stream_idle_timeout_secs"], 5);
        live.set_open(false);
        assert!(lua.load("rb.opt.transport.max_retries = 1").exec().is_err());
        Ok(())
    }

    #[test]
    fn live_options_attribute_a_plugin_call_to_the_plugin() -> mlua::Result<()> {
        let lua = Lua::new();
        crate::base::install(&lua)?;
        let live = collector().install(&lua)?;
        crate::attribution::with_root(
            &lua,
            crate::Root::new(crate::Owner::Plugin("p".into()), "p setup"),
            || lua.load("rb.opt.transport.max_retries = 1").exec(),
        )?;
        let patch = &live.take().patches[0];
        assert_eq!(patch.origin.authority, ConfigAuthority::Plugin("p".into()));
        Ok(())
    }

    #[test]
    fn live_options_read_one_key_and_move_the_patch_generation() -> mlua::Result<()> {
        let lua = Lua::new();
        crate::base::install(&lua)?;
        let live = collector().install(&lua)?;
        assert_eq!(live.patch_generation(), 0, "nothing patched yet");
        assert!(live.has_option("transport"));
        assert!(!live.has_option("ui.spinner"));
        assert_eq!(
            live.option_key("transport", "max_retries"),
            Some(serde_json::json!(3))
        );
        assert_eq!(live.option_key("transport", "missing"), None);
        assert_eq!(live.option_key("ui.spinner", "frames"), None);
        lua.load("rb.opt.transport.max_retries = 9").exec()?;
        assert_eq!(live.patch_generation(), 1, "one patch moved it");
        assert_eq!(
            live.option_key("transport", "max_retries"),
            Some(serde_json::json!(9))
        );
        // A read moves nothing.
        assert_eq!(live.patch_generation(), 1);
        Ok(())
    }

    #[test]
    fn empty_lists_optional_clear_and_failed_assignments() -> mlua::Result<()> {
        use rb_schema::config::McpServeOptions;
        let lua = Lua::new();
        let mut c = collector();
        c.register(
            "mcp.serve",
            McpServeOptions {
                tools: Some(vec!["read_file".into()]),
            },
            |_| Ok(()),
        )
        .unwrap();
        let result = c.collect(
            &lua,
            r#"
            rb.opt.mcp.serve = {tools={}}
            assert(#rb.opt.mcp.serve.tools == 0)
            rb.opt.mcp.serve = {tools=rb.json.null}
            assert(rb.opt.mcp.serve.tools == rb.json.null)
            rb.opt.mcp.serve = {tools=rb.json.array({})}
            assert(#rb.opt.mcp.serve.tools == 0)
        "#,
            origin(),
        )?;
        assert_eq!(result.patches.len(), 3);
        assert_eq!(
            result.effective["mcp.serve"]["tools"],
            serde_json::json!([])
        );
        Ok(())
    }

    #[test]
    fn declaration_has_no_process_or_host_mutation_api_and_errors_are_atomic() {
        for code in [
            "rb.process.spawn({})",
            "rb.opt.transport={max_retries=4,typo=1}",
        ] {
            assert!(collector().collect(&Lua::new(), code, origin()).is_err());
        }
    }
}
