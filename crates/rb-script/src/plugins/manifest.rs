//! `plugin.json` (plugins 1.2): read by Rust, never executed.
//!
//! The reader walks the JSON itself, so an error names the path of the key
//! (`grants.prompt_replace`) and an unknown key at any level is an error
//! naming it, not a silently dropped capability, grant or dependency. A
//! manifest with several mistakes reports them all.

use super::options::OptionSpec;
use rb_schema::plugin::{Access, Capabilities, FsAccess, GrantKind};
use semver::{Version, VersionReq};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The default of `prompt.max_section_bytes`, and its ceiling.
pub const DEFAULT_SECTION_BYTES: usize = 8192;
pub const MAX_SECTION_BYTES: usize = 32_768;

/// The grants a manifest asks for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grants {
    /// The ids of each grant that takes ids.
    pub ids: BTreeMap<GrantKind, Vec<String>>,
    /// The grants that are switches and are on.
    pub switches: Vec<GrantKind>,
}

impl Grants {
    pub fn is_empty(&self) -> bool {
        self.ids.values().all(Vec::is_empty) && self.switches.is_empty()
    }

    pub fn ids(&self, kind: GrantKind) -> &[String] {
        self.ids.get(&kind).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn has_switch(&self, kind: GrantKind) -> bool {
        self.switches.contains(&kind)
    }
}

/// A parsed manifest. A directory with no manifest gets
/// [`Manifest::bare`].
#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    pub name: String,
    pub version: Version,
    pub description: String,
    /// The range over `rb.api_level`.
    pub api: VersionReq,
    pub license: Option<String>,
    pub homepage: Option<String>,
    pub default_enabled: Option<bool>,
    pub depends: BTreeMap<String, VersionReq>,
    pub optional_depends: BTreeMap<String, VersionReq>,
    pub conflicts: Vec<String>,
    pub capabilities: Capabilities,
    pub grants: Grants,
    /// The ids of the sections and variants the plugin registers.
    pub prompt_sections: Vec<String>,
    pub max_section_bytes: usize,
    /// The typed options, by key.
    pub config: BTreeMap<String, OptionSpec>,
    /// The module of the health check, when it is not `<plugin>.health`.
    pub health: Option<String>,
    /// Globs relative to the workspace root of files the plugin reads as
    /// code (plugins 6.2).
    pub project_code: Vec<String>,
    /// The default bindings. They bind at the plugin's rank, unless a spec
    /// entry replaces them.
    pub keys: Vec<rb_schema::plugin::PluginKey>,
    /// The action and panel ids the plugin registers, which `keys` and the
    /// user's bindings may name before the UI half has loaded.
    pub actions: Vec<String>,
    pub panels: Vec<String>,
}

impl Manifest {
    /// What a directory with no manifest loads as: its directory name,
    /// version `0.0.0`, and nothing asked for.
    pub fn bare(dir_name: &str) -> Result<Self, Vec<String>> {
        Self::parse("{}", dir_name)
    }

    /// The manifest in `text` for the plugin in a directory named
    /// `dir_name`. Every mistake is returned, each naming its key.
    pub fn parse(text: &str, dir_name: &str) -> Result<Self, Vec<String>> {
        let root: Value =
            serde_json::from_str(text).map_err(|e| vec![format!("not valid JSON: {e}")])?;
        let mut errors = Vec::new();
        let manifest = read(&root, dir_name, &mut errors);
        match manifest {
            Some(manifest) if errors.is_empty() => Ok(manifest),
            _ => Err(errors),
        }
    }

    /// The module the health check lives in.
    pub fn health_module(&self) -> String {
        self.health
            .clone()
            .unwrap_or_else(|| format!("{}.health", self.name.replace('-', "_")))
    }
}

/// A plugin name: `[a-z][a-z0-9-]{0,31}`.
pub fn valid_plugin_name(name: &str) -> bool {
    let mut chars = name.chars();
    let first = chars.next();
    name.len() <= 32
        && first.is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Whether `name` is the name of a tag family no plugin may take: the
/// host's (`tool`, `mcp`, `plan`, ...) and the policy plugin's (`effect`,
/// `cmd`). A plugin owns the tags under its own name, so with one of these
/// it would state the host's facts or the policy's verdicts.
pub fn reserved_plugin_name(name: &str) -> bool {
    rb_tools::permissions::HOST_TAG_FAMILIES.contains(&name)
        || crate::script::api::permissions::POLICY_TAG_FAMILIES.contains(&name)
}

/// Whether `name` is what the plugin channel calls the user's files, the
/// project's files or the host (`user`, `project`, `host`). A plugin with one
/// of these names would share their payload names and rpc methods.
pub fn channel_owner_name(name: &str) -> bool {
    matches!(name, "user" | "project" | "host")
}

/// The characters of every name part after a prefix (plugins 1.3):
/// `[a-z0-9_.-]{1,64}`.
pub fn valid_name_part(part: &str) -> bool {
    (1..=64).contains(&part.len())
        && part
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-'))
}

type Obj = Map<String, Value>;

const TOP_KEYS: &[&str] = &[
    "name",
    "version",
    "description",
    "api",
    "license",
    "homepage",
    "default_enabled",
    "depends",
    "optional_depends",
    "conflicts",
    "capabilities",
    "grants",
    "prompt",
    "config",
    "health",
    "project_code",
    "keys",
    "actions",
    "panels",
];
const KEY_KEYS: &[&str] = &["mode", "key", "action", "desc", "context"];
const CAPABILITY_KEYS: &[&str] = &["fs", "process", "net", "model", "ask", "env"];
const PLACEHOLDERS: &[&str] = &["$cwd", "$data", "$config", "$home"];

/// `value` as an object, or an error at `path`. Keys outside `allowed` are
/// errors too.
fn object<'a>(
    value: &'a Value,
    path: &str,
    allowed: &[&str],
    errors: &mut Vec<String>,
) -> Option<&'a Obj> {
    let Some(map) = value.as_object() else {
        errors.push(format!("{path}: expected an object"));
        return None;
    };
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            errors.push(format!("unknown key \"{}\"", join(path, key)));
        }
    }
    Some(map)
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn string(map: &Obj, key: &str, path: &str, errors: &mut Vec<String>) -> Option<String> {
    match map.get(key)? {
        Value::String(s) => Some(s.clone()),
        _ => {
            errors.push(format!("{}: expected a string", join(path, key)));
            None
        }
    }
}

fn boolean(map: &Obj, key: &str, path: &str, errors: &mut Vec<String>) -> Option<bool> {
    match map.get(key)? {
        Value::Bool(b) => Some(*b),
        _ => {
            errors.push(format!("{}: expected true or false", join(path, key)));
            None
        }
    }
}

fn strings(value: &Value, path: &str, errors: &mut Vec<String>) -> Vec<String> {
    let Some(items) = value.as_array() else {
        errors.push(format!("{path}: expected an array of strings"));
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item.as_str() {
            Some(s) if !s.is_empty() => Some(s.to_string()),
            _ => {
                errors.push(format!("{path}[{index}]: expected a non-empty string"));
                None
            }
        })
        .collect()
}

fn ranges(map: &Obj, key: &str, errors: &mut Vec<String>) -> BTreeMap<String, VersionReq> {
    let mut out = BTreeMap::new();
    let Some(value) = map.get(key) else {
        return out;
    };
    let Some(entries) = value.as_object() else {
        errors.push(format!(
            "{key}: expected an object of plugin name to version range"
        ));
        return out;
    };
    for (name, range) in entries {
        let path = join(key, name);
        if !valid_plugin_name(name) {
            errors.push(format!("{path}: {name:?} is not a plugin name"));
            continue;
        }
        let Some(text) = range.as_str() else {
            errors.push(format!("{path}: expected a version range string"));
            continue;
        };
        match VersionReq::parse(text) {
            Ok(req) => {
                out.insert(name.clone(), req);
            }
            Err(e) => errors.push(format!("{path}: {text:?} is not a version range: {e}")),
        }
    }
    out
}

fn read(root: &Value, dir_name: &str, errors: &mut Vec<String>) -> Option<Manifest> {
    let map = object(root, "", TOP_KEYS, errors)?;

    let declared = string(map, "name", "", errors);
    let name = match &declared {
        Some(name) if !valid_plugin_name(name) => {
            errors.push(format!(
                "name: {name:?} is not a plugin name (a lowercase letter, then lowercase letters, digits or '-', at most 32 characters)"
            ));
            dir_name.to_string()
        }
        Some(name) if name != dir_name => {
            errors.push(format!(
                "name: {name:?} does not match the directory name {dir_name:?}"
            ));
            name.clone()
        }
        Some(name) => name.clone(),
        None => {
            if !valid_plugin_name(dir_name) {
                errors.push(format!(
                    "the directory name {dir_name:?} is not a plugin name, and plugin.json gives none"
                ));
            }
            dir_name.to_string()
        }
    };
    if reserved_plugin_name(&name) {
        errors.push(format!(
            "name: {name:?} is reserved: the tags {name}.* belong to rustbucket's permission policy"
        ));
    }

    if channel_owner_name(&name) {
        errors.push(format!(
            "name: {name:?} is reserved: the plugin channel names the user's files, the \
             project's files and the host that way"
        ));
    }

    let version = match string(map, "version", "", errors) {
        Some(text) => Version::parse(&text).unwrap_or_else(|e| {
            errors.push(format!("version: {text:?} is not a semantic version: {e}"));
            Version::new(0, 0, 0)
        }),
        None => Version::new(0, 0, 0),
    };
    let api = match string(map, "api", "", errors) {
        Some(text) => VersionReq::parse(&text).unwrap_or_else(|e| {
            errors.push(format!("api: {text:?} is not a version range: {e}"));
            VersionReq::STAR
        }),
        None => VersionReq::parse(">=1").expect("a valid range"),
    };
    let depends = ranges(map, "depends", errors);
    let optional_depends = ranges(map, "optional_depends", errors);
    for dep in depends.keys().chain(optional_depends.keys()) {
        if *dep == name {
            errors.push(format!("depends: {name} cannot depend on itself"));
        }
    }
    let conflicts = match map.get("conflicts") {
        Some(value) => {
            let names = strings(value, "conflicts", errors);
            for conflict in &names {
                if !valid_plugin_name(conflict) {
                    errors.push(format!("conflicts: {conflict:?} is not a plugin name"));
                }
            }
            names
        }
        None => Vec::new(),
    };

    let config = match map.get("config") {
        Some(value) => read_config(value, errors),
        None => BTreeMap::new(),
    };
    let capabilities = match map.get("capabilities") {
        Some(value) => read_capabilities(value, &config, errors),
        None => Capabilities::default(),
    };
    let grants = match map.get("grants") {
        Some(value) => read_grants(value, errors),
        None => Grants::default(),
    };
    let (prompt_sections, max_section_bytes) = match map.get("prompt") {
        Some(value) => read_prompt(value, &name, errors),
        None => (Vec::new(), DEFAULT_SECTION_BYTES),
    };
    let health = string(map, "health", "", errors);
    if let Some(module) = &health
        && (module.is_empty()
            || !module.split('.').all(|part| {
                !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            }))
    {
        errors.push(format!("health: {module:?} is not a module name"));
    }
    let project_code = match map.get("project_code") {
        Some(value) => {
            let globs = strings(value, "project_code", errors);
            for glob in &globs {
                if let Err(e) = globset::Glob::new(glob) {
                    errors.push(format!("project_code: {glob:?} is not a glob: {e}"));
                }
            }
            globs
        }
        None => Vec::new(),
    };

    let ids = |key: &str, errors: &mut Vec<String>| match map.get(key) {
        Some(value) => {
            let ids = strings(value, key, errors);
            for id in &ids {
                if !valid_name_part(id) {
                    errors.push(format!("{key}: {id:?} is not [a-z0-9_.-]{{1,64}}"));
                }
            }
            ids
        }
        None => Vec::new(),
    };
    let actions = ids("actions", errors);
    let panels = ids("panels", errors);
    let keys = match map.get("keys") {
        Some(value) => read_keys(value, errors),
        None => Vec::new(),
    };

    Some(Manifest {
        name,
        version,
        description: string(map, "description", "", errors).unwrap_or_default(),
        api,
        license: string(map, "license", "", errors),
        homepage: string(map, "homepage", "", errors),
        default_enabled: boolean(map, "default_enabled", "", errors),
        depends,
        optional_depends,
        conflicts,
        capabilities,
        grants,
        prompt_sections,
        max_section_bytes,
        config,
        health,
        project_code,
        keys,
        actions,
        panels,
    })
}

/// `keys`: `[{ mode, key, action, desc?, context? }]`.
fn read_keys(value: &Value, errors: &mut Vec<String>) -> Vec<rb_schema::plugin::PluginKey> {
    let Some(items) = value.as_array() else {
        errors.push("keys: expected an array of { mode, key, action, desc }".to_string());
        return Vec::new();
    };
    let mut out = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let path = format!("keys[{index}]");
        let Some(map) = object(item, &path, KEY_KEYS, errors) else {
            continue;
        };
        let required = |key: &str, errors: &mut Vec<String>| match string(map, key, &path, errors) {
            Some(text) if !text.is_empty() => Some(text),
            Some(_) => {
                errors.push(format!("{path}.{key}: must not be empty"));
                None
            }
            None => {
                if !map.contains_key(key) {
                    errors.push(format!("{path}.{key}: required"));
                }
                None
            }
        };
        let (Some(mode), Some(key), Some(action)) = (
            required("mode", errors),
            required("key", errors),
            required("action", errors),
        ) else {
            continue;
        };
        out.push(rb_schema::plugin::PluginKey {
            mode,
            key,
            action,
            desc: string(map, "desc", &path, errors),
            context: string(map, "context", &path, errors),
            layer: None,
            function: false,
        });
    }
    out
}

fn read_config(value: &Value, errors: &mut Vec<String>) -> BTreeMap<String, OptionSpec> {
    let mut out = BTreeMap::new();
    let Some(entries) = value.as_object() else {
        errors.push("config: expected an object of option name to spec".to_string());
        return out;
    };
    for (key, spec) in entries {
        let path = join("config", key);
        if !super::options::valid_option_name(key) {
            errors.push(format!(
                "{path}: an option name is a lowercase letter, then lowercase letters, digits or '_'"
            ));
            continue;
        }
        match OptionSpec::parse(key, spec, &path, errors) {
            Some(parsed) => {
                out.insert(key.clone(), parsed);
            }
            None => continue,
        }
    }
    out
}

fn read_capabilities(
    value: &Value,
    config: &BTreeMap<String, OptionSpec>,
    errors: &mut Vec<String>,
) -> Capabilities {
    let mut caps = Capabilities::default();
    let Some(map) = object(value, "capabilities", CAPABILITY_KEYS, errors) else {
        return caps;
    };
    let access = |key: &str, placeholders: bool, tilde: bool, errors: &mut Vec<String>| {
        map.get(key)
            .map(|value| {
                read_access(
                    value,
                    &join("capabilities", key),
                    placeholders,
                    tilde,
                    config,
                    errors,
                )
            })
            .unwrap_or_default()
    };
    caps.process = access("process", false, false, errors);
    caps.net = access("net", true, false, errors);
    caps.env = access("env", false, false, errors);
    if let Some(fs) = map.get("fs") {
        match fs {
            Value::Bool(flag) => {
                let both = if *flag { Access::Any } else { Access::None };
                caps.fs = FsAccess {
                    read: both.clone(),
                    write: both,
                };
            }
            Value::Object(_) => {
                if let Some(fs) = object(fs, "capabilities.fs", &["read", "write"], errors) {
                    for (key, slot) in [("read", &mut caps.fs.read), ("write", &mut caps.fs.write)]
                    {
                        if let Some(value) = fs.get(key) {
                            *slot = read_access(
                                value,
                                &format!("capabilities.fs.{key}"),
                                true,
                                true,
                                config,
                                errors,
                            );
                        }
                    }
                }
            }
            _ => {
                errors.push("capabilities.fs: expected true, false or { read, write }".to_string())
            }
        }
    }
    for (key, slot) in [("model", &mut caps.model), ("ask", &mut caps.ask)] {
        if let Some(value) = map.get(key) {
            match value {
                Value::Bool(flag) => *slot = *flag,
                _ => errors.push(format!("capabilities.{key}: expected true or false")),
            }
        }
    }
    caps
}

/// A capability value: `false`, `true` or a list. Path capabilities refuse a
/// leading `~` (plugins 1.2) and every `$` placeholder but the ones listed
/// there, and `$opt:<key>` must name a declared option.
fn read_access(
    value: &Value,
    path: &str,
    placeholders: bool,
    tilde: bool,
    config: &BTreeMap<String, OptionSpec>,
    errors: &mut Vec<String>,
) -> Access {
    match value {
        Value::Bool(false) => Access::None,
        Value::Bool(true) => Access::Any,
        Value::Array(_) => {
            let names = strings(value, path, errors);
            for name in &names {
                if tilde && name.starts_with('~') {
                    errors.push(format!(
                        "{path}: {name:?} starts with '~', which is not a placeholder. Use $home"
                    ));
                }
                if name.starts_with('$') {
                    let known = placeholders
                        && (PLACEHOLDERS
                            .iter()
                            .any(|p| name == p || name.starts_with(&format!("{p}/")))
                            || name.strip_prefix("$opt:").is_some_and(|rest| {
                                let key = rest.split('/').next().unwrap_or(rest);
                                config.contains_key(key)
                            }));
                    if !known {
                        errors.push(format!(
                            "{path}: {name:?} is not a placeholder here ($cwd, $data, $config, $home, or $opt:<option> naming a declared option)"
                        ));
                    }
                }
            }
            if names.is_empty() {
                Access::None
            } else {
                Access::Only(names)
            }
        }
        _ => {
            errors.push(format!(
                "{path}: expected true, false or an array of strings"
            ));
            Access::None
        }
    }
}

fn read_grants(value: &Value, errors: &mut Vec<String>) -> Grants {
    let keys: Vec<&str> = GrantKind::ALL.iter().map(|kind| kind.key()).collect();
    let mut grants = Grants::default();
    let Some(map) = object(value, "grants", &keys, errors) else {
        return grants;
    };
    for kind in GrantKind::ALL {
        let Some(value) = map.get(kind.key()) else {
            continue;
        };
        let path = format!("grants.{}", kind.key());
        if kind.takes_ids() {
            let ids = strings(value, &path, errors);
            for id in &ids {
                if id.chars().any(char::is_whitespace) {
                    errors.push(format!("{path}: {id:?} holds whitespace"));
                }
                // A grant names what it covers. Only a result rewrite may
                // cover every tool (plugins 6.4): a wildcard elsewhere would
                // reach what the user never saw named, and for a prompt
                // section no file hash could be checked.
                if id == "*" && kind != GrantKind::ToolResultReplace {
                    errors.push(format!(
                        "{path}: \"*\" covers everything: name each id (only tool_result_replace \
                         takes \"*\")"
                    ));
                    continue;
                }
                // No grant covers a protected section, and an agent's own
                // prompt changes through the agent (plugins 16.2, 16.3).
                if kind == GrantKind::PromptReplace {
                    if rb_agent::prompt::sections::is_protected(id) {
                        errors.push(format!(
                            "{path}: {id} is protected: no plugin replaces or removes it"
                        ));
                    } else if id == "core.agent" {
                        errors.push(format!(
                            "{path}: core.agent is an agent's own prompt: ask for agent_patch \
                             naming the agent"
                        ));
                    }
                }
            }
            if !ids.is_empty() {
                grants.ids.insert(kind, ids);
            }
        } else {
            match value {
                Value::Bool(true) => grants.switches.push(kind),
                Value::Bool(false) => {}
                _ => errors.push(format!("{path}: expected true or false")),
            }
        }
    }
    grants
}

fn read_prompt(value: &Value, plugin: &str, errors: &mut Vec<String>) -> (Vec<String>, usize) {
    let mut sections = Vec::new();
    let mut max = DEFAULT_SECTION_BYTES;
    let Some(map) = object(value, "prompt", &["sections", "max_section_bytes"], errors) else {
        return (sections, max);
    };
    if let Some(value) = map.get("sections") {
        for id in strings(value, "prompt.sections", errors) {
            // The prefix is the plugin's: it cannot declare another owner's
            // section, and the id has the name rule's characters.
            match id.strip_prefix(plugin).and_then(|rest| rest.strip_prefix('.')) {
                Some(rest) if valid_name_part(rest) => sections.push(id),
                _ => errors.push(format!(
                    "prompt.sections: {id:?} is not \"{plugin}.<name>\" with a name of [a-z0-9_.-]{{1,64}}"
                )),
            }
        }
    }
    if let Some(value) = map.get("max_section_bytes") {
        match value.as_u64() {
            Some(n) if (1..=MAX_SECTION_BYTES as u64).contains(&n) => max = n as usize,
            _ => errors.push(format!(
                "prompt.max_section_bytes: expected an integer from 1 to {MAX_SECTION_BYTES}"
            )),
        }
    }
    (sections, max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value, dir: &str) -> Result<Manifest, Vec<String>> {
        Manifest::parse(&value.to_string(), dir)
    }

    fn errors(value: Value, dir: &str) -> Vec<String> {
        parse(value, dir).expect_err("a manifest with mistakes")
    }

    #[test]
    fn keys_actions_and_panels_parse_and_name_their_mistakes() {
        let manifest = parse(
            json!({
                "name": "git",
                "keys": [
                    { "mode": "normal", "key": "<C-g>", "action": "git.status", "desc": "Status" },
                    { "mode": "insert", "key": "<C-b>", "action": "/branch", "context": "composer" }
                ],
                "actions": ["git.status"],
                "panels": ["git.log"]
            }),
            "git",
        )
        .unwrap();
        assert_eq!(manifest.keys.len(), 2);
        assert_eq!(manifest.keys[0].action, "git.status");
        assert_eq!(manifest.keys[0].desc.as_deref(), Some("Status"));
        assert_eq!(manifest.keys[1].context.as_deref(), Some("composer"));
        assert_eq!(manifest.actions, ["git.status"]);
        assert_eq!(manifest.panels, ["git.log"]);
        let found = errors(
            json!({
                "name": "git",
                "keys": [{ "mode": "normal", "key": "x" }, { "mode": "normal", "key": "y", "action": "a", "lhs": 1 }],
                "actions": ["Bad Name"],
                "panels": "git.log"
            }),
            "git",
        );
        for expected in [
            "keys[0].action: required",
            "unknown key \"keys[1].lhs\"",
            "actions: \"Bad Name\"",
            "panels: expected an array",
        ] {
            assert!(
                found.iter().any(|e| e.contains(expected)),
                "{expected}: {found:?}"
            );
        }
    }

    #[test]
    fn the_documented_manifest_parses_in_full() {
        let manifest = parse(
            json!({
                "name": "web-search",
                "version": "1.2.0",
                "description": "A web_search tool",
                "api": ">=1, <2",
                "license": "MIT",
                "homepage": "https://example.org/rb-web-search",
                "default_enabled": false,
                "depends": { "ui": ">=1" },
                "optional_depends": { "themes": ">=1" },
                "conflicts": ["other-search"],
                "capabilities": {
                    "fs": { "read": ["$cwd"], "write": [] },
                    "process": [],
                    "net": ["api.search.brave.com", "$opt:searxng_url"],
                    "model": false,
                    "ask": false,
                    "env": ["BRAVE_API_KEY"]
                },
                "grants": {
                    "prompt_replace": [],
                    "tool_replace": ["web_fetch"],
                    "wake": true,
                    "ui_control": false
                },
                "prompt": { "sections": ["web-search.guidance"], "max_section_bytes": 4096 },
                "config": {
                    "backend": { "type": "enum", "values": ["searxng", "brave"], "default": null },
                    "max_results": { "type": "integer", "default": 8, "min": 1, "max": 20 },
                    "searxng_url": { "type": "string", "default": null },
                    "api_key": { "type": "string", "default": null, "sensitive": true }
                },
                "health": "web_search.health",
                "project_code": [".search/**"]
            }),
            "web-search",
        )
        .expect("parses");
        assert_eq!(manifest.name, "web-search");
        assert_eq!(manifest.version, Version::new(1, 2, 0));
        assert_eq!(manifest.default_enabled, Some(false));
        assert_eq!(manifest.depends.len(), 1);
        assert_eq!(manifest.optional_depends.len(), 1);
        assert_eq!(manifest.conflicts, ["other-search"]);
        assert_eq!(
            manifest.capabilities.fs.read,
            Access::Only(vec!["$cwd".to_string()])
        );
        assert!(manifest.capabilities.fs.write.is_none());
        assert_eq!(
            manifest.capabilities.net,
            Access::Only(vec![
                "api.search.brave.com".into(),
                "$opt:searxng_url".into()
            ])
        );
        assert_eq!(manifest.grants.ids(GrantKind::ToolReplace), ["web_fetch"]);
        assert!(manifest.grants.has_switch(GrantKind::Wake));
        assert!(!manifest.grants.has_switch(GrantKind::UiControl));
        assert_eq!(manifest.prompt_sections, ["web-search.guidance"]);
        assert_eq!(manifest.max_section_bytes, 4096);
        assert_eq!(manifest.config.len(), 4);
        assert_eq!(manifest.health_module(), "web_search.health");
        assert_eq!(manifest.project_code, [".search/**"]);
    }

    #[test]
    fn a_directory_with_no_manifest_loads_bare() {
        let manifest = Manifest::bare("notes").expect("a bare plugin");
        assert_eq!(manifest.name, "notes");
        assert_eq!(manifest.version, Version::new(0, 0, 0));
        assert!(manifest.depends.is_empty());
        assert!(manifest.grants.is_empty());
        assert_eq!(manifest.capabilities, Capabilities::default());
        assert!(manifest.prompt_sections.is_empty());
        assert_eq!(manifest.default_enabled, None);
        assert_eq!(manifest.health_module(), "notes.health");
        assert!(
            Manifest::bare("Not A Name").is_err(),
            "the directory name must be a name"
        );
    }

    #[test]
    fn an_unknown_key_at_any_level_is_an_error_naming_it() {
        let errors = errors(
            json!({
                "nmae": "typo",
                "capabilities": { "network": true },
                "grants": { "wake": true, "teleport": true },
                "prompt": { "sections": [], "sizes": 1 }
            }),
            "p",
        );
        assert!(
            errors.contains(&"unknown key \"nmae\"".to_string()),
            "{errors:?}"
        );
        assert!(
            errors.contains(&"unknown key \"capabilities.network\"".to_string()),
            "{errors:?}"
        );
        assert!(
            errors.contains(&"unknown key \"grants.teleport\"".to_string()),
            "{errors:?}"
        );
        assert!(
            errors.contains(&"unknown key \"prompt.sizes\"".to_string()),
            "{errors:?}"
        );
    }

    #[test]
    fn the_name_must_be_a_name_and_match_the_directory() {
        assert!(
            errors(json!({ "name": "other" }), "p")[0]
                .contains("does not match the directory name")
        );
        assert!(errors(json!({ "name": "Bad_Name" }), "p")[0].contains("is not a plugin name"));
        assert!(parse(json!({ "name": "p" }), "p").is_ok());
        let long = "a".repeat(33);
        assert!(errors(json!({}), &long)[0].contains("not a plugin name"));
    }

    /// Regression: a plugin named `effect` owned the `effect.*` tags by its
    /// name. Every family of the host and the policy is refused, with a
    /// plugin.json or without.
    #[test]
    fn the_names_of_reserved_tag_families_are_refused() {
        for name in [
            "effect", "cmd", "tool", "category", "access", "via", "mcp", "shell", "plan",
        ] {
            let declared = errors(json!({ "name": name }), name);
            assert!(declared[0].contains("is reserved"), "{name}: {declared:?}");
            assert!(Manifest::bare(name).is_err(), "{name}");
        }
        assert!(parse(json!({}), "effects").is_ok());
    }

    /// Regression: `rb.emit` and `rb.rpc.register` name the user's files
    /// `user` and the project's `project`, so a plugin of that name shared
    /// their payloads and methods.
    #[test]
    fn the_names_the_plugin_channel_gives_the_users_files_are_refused() {
        for name in ["user", "project", "host"] {
            let declared = errors(json!({ "name": name }), name);
            assert!(declared[0].contains("is reserved"), "{name}: {declared:?}");
            assert!(Manifest::bare(name).is_err(), "{name}");
        }
        assert!(parse(json!({}), "users").is_ok());
    }

    #[test]
    fn versions_and_ranges_must_parse() {
        let errors = errors(
            json!({
                "version": "one",
                "api": "most",
                "depends": { "x": "~~", "Bad": ">=1" },
                "conflicts": ["ok", "Not Ok"]
            }),
            "p",
        );
        assert!(
            errors.iter().any(|e| e.starts_with("version:")),
            "{errors:?}"
        );
        assert!(errors.iter().any(|e| e.starts_with("api:")), "{errors:?}");
        assert!(
            errors.iter().any(|e| e.starts_with("depends.x:")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|e| e.starts_with("depends.Bad:")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|e| e.starts_with("conflicts:")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_plugin_cannot_depend_on_itself() {
        assert!(
            errors(json!({ "depends": { "p": ">=1" } }), "p")[0]
                .contains("cannot depend on itself")
        );
    }

    #[test]
    fn a_capability_path_may_not_start_with_a_tilde_or_an_unknown_placeholder() {
        let errors = errors(
            json!({
                "config": { "url": { "type": "string" } },
                "capabilities": {
                    "fs": { "read": ["~/notes", "$cwd/src", "$nowhere"], "write": ["$data"] },
                    "net": ["$opt:url", "$opt:missing"]
                }
            }),
            "p",
        );
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("capabilities.fs.read") && e.contains("~/notes"))
        );
        assert!(errors.iter().any(|e| e.contains("$nowhere")));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("capabilities.net") && e.contains("$opt:missing"))
        );
    }

    #[test]
    fn fs_may_be_a_flag() {
        let manifest = parse(json!({ "capabilities": { "fs": true } }), "p").unwrap();
        assert_eq!(manifest.capabilities.fs.read, Access::Any);
        assert_eq!(manifest.capabilities.fs.write, Access::Any);
        let manifest = parse(
            json!({ "capabilities": { "fs": false, "process": true } }),
            "p",
        )
        .unwrap();
        assert!(manifest.capabilities.fs.read.is_none());
        assert_eq!(manifest.capabilities.process, Access::Any);
    }

    #[test]
    fn grants_take_ids_or_a_switch_and_nothing_else() {
        let errors = errors(
            json!({ "grants": { "tool_replace": true, "wake": ["x"], "agent_patch": [""] } }),
            "p",
        );
        assert_eq!(errors.len(), 3, "{errors:?}");
    }

    #[test]
    fn a_grant_for_a_protected_section_is_a_manifest_error() {
        let errors = errors(
            json!({
                "grants": { "prompt_replace": ["core.instructions", "core.agent", "core.base.tools"] }
            }),
            "p",
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("core.instructions is protected")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("core.agent is an agent's own prompt"))
        );
        assert!(!errors.iter().any(|e| e.contains("core.base.tools")));
    }

    /// The runtime's `prompt` component's texts are ordinary sections: a
    /// grant may name one, or the group `core.base`.
    #[test]
    fn a_grant_may_name_the_runtimes_core_text() {
        let manifest = parse(
            json!({ "name": "p", "grants": { "prompt_replace": [
                "core.base", "core.base.safety", "core.subagent", "core.reminders", "core.compact"
            ] } }),
            "p",
        );
        assert!(manifest.is_ok(), "{manifest:?}");
    }

    /// A wildcard names nothing the user could check: only a result rewrite
    /// may cover every tool.
    #[test]
    fn a_wildcard_grant_is_a_manifest_error_but_for_tool_results() {
        for key in [
            "prompt_replace",
            "agent_patch",
            "tool_replace",
            "ui_replace",
        ] {
            let errors = errors(json!({ "grants": { key: ["*"] } }), "p");
            assert_eq!(errors.len(), 1, "{key}: {errors:?}");
            assert!(
                errors[0].contains("only tool_result_replace takes"),
                "{errors:?}"
            );
        }
        assert!(
            parse(
                json!({ "name": "p", "grants": { "tool_result_replace": ["*"] } }),
                "p"
            )
            .is_ok()
        );
    }

    #[test]
    fn a_prompt_section_carries_the_plugins_prefix() {
        let errors = errors(
            json!({ "prompt": { "sections": ["other.x", "p.ok", "p.BAD", "p"], "max_section_bytes": 40000 } }),
            "p",
        );
        assert_eq!(errors.len(), 4, "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("max_section_bytes")));
    }

    #[test]
    fn project_code_must_be_globs_and_health_a_module() {
        let errors = errors(
            json!({ "project_code": ["a/[b"], "health": "has space" }),
            "p",
        );
        assert_eq!(errors.len(), 2, "{errors:?}");
    }

    #[test]
    fn every_mistake_is_reported_at_once() {
        let errors = errors(
            json!({ "version": 1, "description": 2, "default_enabled": "yes" }),
            "p",
        );
        assert_eq!(errors.len(), 3, "{errors:?}");
    }

    #[test]
    fn text_that_is_not_json_is_one_error() {
        let errors = Manifest::parse("{ not json", "p").unwrap_err();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("not valid JSON"));
        assert!(Manifest::parse("[]", "p").unwrap_err()[0].contains("expected an object"));
    }
}
