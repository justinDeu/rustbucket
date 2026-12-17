//! The stubs of `rb.opt` and `rb.vm`.
//!
//! `rb.opt` is typed from the options the hosts register: the registered
//! defaults (`ConfigCollector::defaults`) are the one list of paths, so a new
//! option shows up in the stubs with no edit here. A default tells the shape
//! of an option but not all of its type: a `None` is null, an empty list or
//! map says nothing about its items. [`REFINED`] names those few by path, and
//! a test fails when a refinement names a path no option has.

use super::{Names, field_key, ident_part};
use serde_json::Value as Json;
use std::collections::BTreeMap;

/// The root class of `rb.opt`.
pub const ROOT_CLASS: &str = "rb.Opt";

/// Types a default cannot show, by option path. Everything else comes from
/// the default's own JSON type.
pub const REFINED: &[(&str, &str)] = &[
    ("claims", "table<string, string>"),
    ("compaction.model", "string"),
    ("dirs.add", "string[]"),
    ("format.formatters_by_ft", "table<string, string[]>"),
    (
        "format.formatters",
        "table<string, { command?: string, args?: string[], stdin?: boolean, exit_codes?: integer[], timeout_ms?: integer, cwd?: (\"file\"|\"project\"), env?: table<string, string> }>",
    ),
    ("inject.wake_clients", "string[]"),
    (
        "mcp.servers",
        "table<string, { type?: string, command?: string, args?: string[], env?: table<string, string>, cwd?: string, url?: string, headers?: table<string, string>, headersHelper?: string, oauth?: { clientId?: string, callbackPort?: integer, authServerMetadataUrl?: string, scopes?: string[] }, enabled?: boolean, timeout?: integer, startupTimeout?: integer, includeTools?: string[], excludeTools?: string[], trustAnnotations?: boolean }>",
    ),
    ("mcp.serve.tools", "string[]"),
    ("models.default", "string"),
    (
        "models.aliases",
        "table<string, { model?: string, effort?: rb.ReasoningEffort }>",
    ),
    (
        "models.agents",
        "table<string, { model?: string, effort?: rb.ReasoningEffort }>",
    ),
    ("models.child.model", "string"),
    ("models.child.effort", "rb.ReasoningEffort"),
    ("models.reasoning_effort", "rb.ReasoningEffort"),
    (
        "models.delegation",
        r#"("manual"|"balanced"|"proactive"|"orchestrator")"#,
    ),
    ("models.small", "string"),
    ("models.max_output_tokens", "integer"),
    ("models.registry.path", "string"),
    ("models.registry.url", "string"),
    (
        "permissions.modes",
        "table<string, { reviewer?: { provider?: string, model?: string, policy?: string, trusted_environment?: string[], max_input_bytes?: integer, max_output_tokens?: integer, max_response_bytes?: integer, max_consecutive_denials?: integer, max_total_denials?: integer, max_provider_failures?: integer, max_attempts?: integer, retry_base_ms?: integer, retry_max_ms?: integer, idle_timeout_ms?: integer, recent_calls?: integer, effort?: string } }>",
    ),
    ("permissions.protected", "string[]"),
    ("permissions.read_deny", "string[]"),
    ("prompt.max_total_bytes", "integer"),
    ("shell.env_passthrough", "string[]"),
    ("prompt.owner", "table<string, string>"),
    ("prompt.use", "table<string, string>"),
    ("prompt.remove", "string[]"),
    ("tools.disabled", "string[]"),
    ("transport.max_retry_delay_secs", "integer"),
    ("ui.dictation.hotkey", "string"),
    ("ui.dictation.refine.command", "string[]"),
    ("ui.dictation.refine.prompt", "string"),
    ("ui.dictation.refine.prompt_file", "string"),
    ("ui.dictation.stt.command", "string[]"),
    (
        "ui.dictation.stt.api",
        "{ base_url?: string, api_key_env?: string, model?: string }",
    ),
    ("ui.dictation.stt.whisper_cpp.binary", "string"),
    ("ui.dictation.stt.whisper_cpp.model", "string"),
    ("ui.dictation.stt.whisper_cpp.prompt", "string"),
    ("ui.dictation.stt.whisper_cpp.prompt_file", "string"),
    (
        "ui.keymaps.bindings",
        "{ mode: string, key: string, action: string, context?: string }[]",
    ),
    ("ui.keymaps.disabled", "{ mode: string, key: string }[]"),
    (
        "ui.messages.routes",
        "{ filter?: rb.ui.msg.Filter, view?: string, opts?: rb.ui.msg.RouteOpts }[]",
    ),
    ("ui.messages.history", "integer"),
    ("ui.panels.default_hidden", "string[]"),
    ("ui.statusline.left", "string[]"),
    ("ui.statusline.center", "string[]"),
    ("ui.statusline.right", "string[]"),
    (
        "ui.statusline.separators",
        "{ left?: string, right?: string }",
    ),
    (
        "ui.statusline.segments",
        "table<string, { style?: string, prefix?: string, suffix?: string, hide?: boolean, min_width?: integer }>",
    ),
    ("ui.statusline.mode.text", "table<string, string>"),
];

/// The option tree: a leaf holds a registered default, a branch holds the
/// options below it.
enum Node {
    Leaf(Json),
    Branch(BTreeMap<String, Node>),
}

/// Registered paths (`ui.enabled`, `todo`) as one tree. An object default is
/// a branch too, so `todo.enabled` is a path of the tree whichever way it was
/// registered.
fn tree(defaults: &BTreeMap<String, Json>) -> BTreeMap<String, Node> {
    let mut root = BTreeMap::new();
    for (path, value) in defaults {
        let parts: Vec<&str> = path.split('.').collect();
        insert(&mut root, &parts, value);
    }
    root
}

fn insert(branch: &mut BTreeMap<String, Node>, parts: &[&str], value: &Json) {
    let (first, rest) = parts.split_first().expect("a path has a part");
    if rest.is_empty() {
        let node = match value {
            Json::Object(map) if !map.is_empty() => {
                let mut inner = BTreeMap::new();
                for (key, value) in map {
                    insert(&mut inner, &[key.as_str()], value);
                }
                Node::Branch(inner)
            }
            other => Node::Leaf(other.clone()),
        };
        match (branch.get_mut(*first), node) {
            (Some(Node::Branch(into)), Node::Branch(from)) => into.extend(from),
            (_, node) => {
                branch.insert((*first).to_string(), node);
            }
        }
        return;
    }
    let entry = branch
        .entry((*first).to_string())
        .or_insert_with(|| Node::Branch(BTreeMap::new()));
    if let Node::Branch(inner) = entry {
        insert(inner, rest, value);
    }
}

/// Every option path of `defaults`, down to the leaves: `todo.enabled`,
/// `ui.key_hints.delay_ms`. A leaf that holds an empty map is a path too.
/// A map a refinement types as `table<...>` is a leaf of its own: its keys
/// are the user's (per-mode words), not option paths.
pub fn option_paths(defaults: &BTreeMap<String, Json>) -> Vec<String> {
    fn walk(prefix: &str, branch: &BTreeMap<String, Node>, out: &mut Vec<String>) {
        for (key, node) in branch {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            let refined_map = REFINED
                .iter()
                .any(|(p, ty)| *p == path && ty.starts_with("table<"));
            match node {
                Node::Leaf(_) => out.push(path),
                Node::Branch(inner) if refined_map => out.push(path),
                Node::Branch(inner) => {
                    out.push(path.clone());
                    walk(&path, inner, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk("", &tree(defaults), &mut out);
    out
}

fn pascal(text: &str) -> String {
    ident_part(text)
        .split('_')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let mut chars = p.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

/// The LuaCATS type a JSON value shows. Nested objects become classes,
/// written to `classes`.
fn json_type(
    value: &Json,
    path: &str,
    class: &str,
    classes: &mut String,
    names: &mut Names,
) -> String {
    if let Some((_, ty)) = REFINED.iter().find(|(p, _)| *p == path) {
        return (*ty).to_string();
    }
    match value {
        Json::Bool(_) => "boolean".to_string(),
        Json::Number(n) if n.is_f64() => "number".to_string(),
        Json::Number(_) => "integer".to_string(),
        Json::String(_) => "string".to_string(),
        Json::Array(items) => match items.first() {
            Some(first) if items.iter().all(|i| same_kind(i, first)) => {
                let inner = json_type(first, path, &format!("{class}Item"), classes, names);
                if inner.contains('|') {
                    format!("({inner})[]")
                } else {
                    format!("{inner}[]")
                }
            }
            Some(_) => "any[]".to_string(),
            None => "any[]".to_string(),
        },
        Json::Object(map) if map.is_empty() => "table<string, any>".to_string(),
        Json::Object(_) => {
            // An object inside a list: no option path below it.
            let mut branch = BTreeMap::new();
            if let Json::Object(map) = value {
                for (key, value) in map {
                    insert(&mut branch, &[key.as_str()], value);
                }
            }
            class_for(&branch, path, class, classes, names)
        }
        Json::Null => "any".to_string(),
    }
}

fn same_kind(a: &Json, b: &Json) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

fn describe(value: &Json) -> String {
    let text = value.to_string();
    if value.is_null() || text.len() > 60 {
        String::new()
    } else {
        format!(" Default: `{}`.", text.replace(['\r', '\n'], " "))
    }
}

/// Write the class of `branch`, then return its name. The classes below it
/// follow in `classes`.
fn class_for(
    branch: &BTreeMap<String, Node>,
    path: &str,
    wanted: &str,
    classes: &mut String,
    names: &mut Names,
) -> String {
    let class = names.unique(wanted);
    let mut nested = String::new();
    let mut text = format!("---@class {class}\n");
    for (key, node) in branch {
        let child_path = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        let child_class = format!("{class}.{}", pascal(key));
        let (ty, note) = match node {
            Node::Leaf(value) => (
                json_type(value, &child_path, &child_class, &mut nested, names),
                describe(value),
            ),
            Node::Branch(inner) => (
                REFINED
                    .iter()
                    .find(|(p, _)| *p == child_path)
                    .map(|(_, t)| (*t).to_string())
                    .unwrap_or_else(|| {
                        class_for(inner, &child_path, &child_class, &mut nested, names)
                    }),
                String::new(),
            ),
        };
        text.push_str(&format!("---@field {} {}?{}\n", field_key(key), ty, note));
    }
    text.push('\n');
    classes.push_str(&text);
    classes.push_str(&nested);
    class
}

/// The stub file of `rb.opt`: the class tree and the one assignment.
pub fn opt_stub(defaults: &BTreeMap<String, Json>) -> String {
    let mut classes = String::new();
    let mut names = Names::default();
    let root = class_for(&tree(defaults), "", ROOT_CLASS, &mut classes, &mut names);
    format!(
        "---The options of this session. Set them in `init.lua` while the files load: \
         `rb.opt.todo.enabled = false`.\n\
         {classes}---@class rb\n---@field opt {root}\n\n---@type {root}\nrb.opt = {{}}\n"
    )
}

/// `rb.vm`, as `install_vm` and `set_vm_field` make it. A test in rb-script
/// holds the real table to this list.
pub const VM_STUB: &str = r#"---Which VM the script runs in.
---@class rb.Vm
---@field kind ("session"|"daemon"|"ui") The VM that runs this code.
---@field scratch boolean Whether the VM is a scratch one (a plugin spec test or a dry load).
---@field session_id string? The session the VM serves. Set in a session VM once it is bound.

---@class rb
---@field vm rb.Vm

---@type rb.Vm
rb.vm = {}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn defaults() -> BTreeMap<String, Json> {
        [
            ("todo", json!({"enabled": true, "nudge_after_turns": 0})),
            ("ui.enabled", json!(true)),
            ("ui.timing", json!({"delay_ms": 30, "ratio": 0.5})),
            ("format", json!({"formatters_by_ft": {}, "name": null})),
            ("misc", json!({"disabled": [], "names": ["a"]})),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
    }

    #[test]
    fn json_shapes_become_typed_fields() {
        let text = opt_stub(&defaults());
        assert!(text.contains("---@class rb.Opt.Todo\n"), "{text}");
        assert!(
            text.contains("---@field nudge_after_turns integer?"),
            "{text}"
        );
        assert!(text.contains("---@field ratio number?"), "{text}");
        assert!(text.contains("---@field enabled boolean?"), "{text}");
        assert!(text.contains("---@field ui rb.Opt.Ui?"), "{text}");
        assert!(
            text.contains("---@field timing rb.Opt.Ui.Timing?"),
            "{text}"
        );
        assert!(text.contains("---@field names string[]?"), "{text}");
        assert!(text.contains("---@field disabled any[]?"), "{text}");
        assert!(text.contains("---@field name any?"), "{text}");
        assert!(text.contains("---@field opt rb.Opt"), "{text}");
    }

    #[test]
    fn every_path_is_listed_down_to_the_leaves() {
        let paths = option_paths(&defaults());
        for want in [
            "todo",
            "todo.enabled",
            "ui",
            "ui.enabled",
            "ui.timing.delay_ms",
        ] {
            assert!(paths.iter().any(|p| p == want), "{want} in {paths:?}");
        }
    }

    #[test]
    fn the_output_parses() {
        let lua = mlua::Lua::new();
        lua.load(opt_stub(&defaults())).into_function().unwrap();
        lua.load(VM_STUB).into_function().unwrap();
    }
}
