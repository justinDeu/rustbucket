//! A tool defined outside Rust: what `rb.tools.register` and a plugin's
//! `tools/*.json` say, read strictly.
//!
//! Both forms parse the same JSON. The functions a Lua spec holds (`run`, and
//! `command.args` as a function) never reach it: the binding takes them out
//! and says only that they were there. An unknown key, a wrong type and a
//! schema keyword outside the subset are errors that name the field, never
//! dropped silently.

use rb_schema::tool::{
    Concurrency, PermissionParamSpec, ToolCategory, ToolDescriptor, ToolEffect, ToolPermissionSpec,
};
use rb_tools::schema_check;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::time::Duration;

/// A run tool's wall clock when the spec names none.
pub const RUN_TIMEOUT: Duration = Duration::from_millis(120_000);
/// A process tool's.
pub const COMMAND_TIMEOUT: Duration = Duration::from_millis(30_000);
/// The most a process tool captures of each stream when the spec names none.
pub const COMMAND_OUTPUT_BYTES: usize = 1 << 20;
/// The longest `timeout_ms` a spec may ask for, one hour.
const MAX_TIMEOUT_MS: u64 = 3_600_000;
/// The largest `max_output_bytes` a spec may ask for.
const MAX_OUTPUT_BYTES: u64 = 64 << 20;

/// What a tool does when called.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// A Lua function.
    Run,
    /// One program, started with no shell.
    Command(CommandSpec),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Args,
    pub env: BTreeMap<String, String>,
    /// Pipe this string input to the process instead of including it in argv.
    pub stdin_param: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Args {
    Static(Vec<String>),
    /// A Lua function of the input makes them.
    Function,
}

/// An input parameter that names a path the call reads or writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathResource {
    pub param: String,
    pub access: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub action: Action,
    pub category: ToolCategory,
    pub resources: Vec<PathResource>,
    /// The input parameter that holds a shell command the gate analyses.
    pub command_param: Option<String>,
    pub default_effect: Option<ToolEffect>,
    pub concurrency: Concurrency,
    pub timeout: Duration,
    /// `None`: the session's result cap decides, for a run tool.
    pub max_output_bytes: Option<usize>,
    pub nonzero_is_error: bool,
    pub replace: bool,
}

/// What a Lua spec held that JSON cannot.
#[derive(Clone, Copy, Debug, Default)]
pub struct LuaFns {
    pub run: bool,
    pub args: bool,
}

const TOP_KEYS: &[&str] = &[
    "name",
    "description",
    "input_schema",
    "command",
    "permission",
    "concurrency",
    "timeout_ms",
    "max_output_bytes",
    "nonzero_is_error",
    "replace",
];

/// A tool name: what a provider accepts of one, and no `mcp__` prefix, which
/// names a tool of an MCP server and the tags that come with it.
pub fn valid_name(name: &str) -> Result<(), String> {
    let ok = (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok {
        return Err(format!("name {name:?} must match [a-zA-Z0-9_-]{{1,64}}"));
    }
    if name.starts_with("mcp__") {
        return Err(format!(
            "name {name:?} starts with mcp__, which is for the tools of MCP servers"
        ));
    }
    Ok(())
}

impl ToolSpec {
    /// Read `spec`. `fns` says which functions the Lua table held, which are
    /// not in `spec`.
    pub fn parse(spec: &Value, fns: LuaFns) -> Result<ToolSpec, String> {
        let Some(map) = spec.as_object() else {
            return Err("the spec must be a table".to_string());
        };
        for key in map.keys() {
            if !TOP_KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "unknown key {key:?} (known: {}, and run)",
                    TOP_KEYS.join(", ")
                ));
            }
        }
        let name = string(map, "name")?;
        valid_name(&name)?;
        let description = string(map, "description")?;
        if description.trim().is_empty() {
            return Err("description: must not be empty".to_string());
        }
        let mut input_schema = map
            .get("input_schema")
            .cloned()
            .ok_or("input_schema: required")?;
        schema_check::normalize(&mut input_schema);
        schema_check::check_schema(&input_schema)?;

        let action = match (fns.run, map.get("command")) {
            (true, Some(_)) => return Err("a tool has run or command, never both".to_string()),
            (true, None) => Action::Run,
            (false, None) => {
                return Err(if fns.args {
                    "command.args is a function but there is no command".to_string()
                } else {
                    "a tool needs run or command".to_string()
                });
            }
            (false, Some(command)) => Action::Command(parse_command(command, fns, &input_schema)?),
        };
        let is_command = matches!(action, Action::Command(_));

        let permission = match map.get("permission") {
            None => Permission::default(),
            Some(value) => parse_permission(value, &input_schema, is_command)?,
        };
        let category = permission.category.unwrap_or(if is_command {
            ToolCategory::Execute
        } else {
            ToolCategory::Other
        });

        let concurrency = match map.get("concurrency") {
            None => Concurrency::Exclusive,
            Some(Value::String(word)) if word == "shared" => Concurrency::Shared,
            Some(Value::String(word)) if word == "exclusive" => Concurrency::Exclusive,
            Some(_) => return Err("concurrency: must be \"shared\" or \"exclusive\"".to_string()),
        };
        let timeout = match map.get("timeout_ms") {
            None if is_command => COMMAND_TIMEOUT,
            None => RUN_TIMEOUT,
            Some(value) => {
                let ms = whole(value, "timeout_ms", 1, MAX_TIMEOUT_MS)?;
                Duration::from_millis(ms)
            }
        };
        let max_output_bytes = match map.get("max_output_bytes") {
            None if is_command => Some(COMMAND_OUTPUT_BYTES),
            None => None,
            Some(value) => Some(whole(value, "max_output_bytes", 1, MAX_OUTPUT_BYTES)? as usize),
        };
        let nonzero_is_error = match map.get("nonzero_is_error") {
            None => true,
            Some(_) if !is_command => {
                return Err("nonzero_is_error: only for a tool with a command".to_string());
            }
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err("nonzero_is_error: must be a boolean".to_string()),
        };
        let replace = match map.get("replace") {
            None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err("replace: must be a boolean".to_string()),
        };
        Ok(ToolSpec {
            name,
            description,
            input_schema,
            action,
            category,
            resources: permission.resources,
            command_param: permission.command_param,
            default_effect: permission.default_effect,
            concurrency,
            timeout,
            max_output_bytes,
            nonzero_is_error,
            replace,
        })
    }

    /// The descriptor the model and the permission layer see. `tags` say who
    /// defined the tool. `argv` is a process tool's arguments for this call,
    /// when a function made them.
    pub fn descriptor(&self, tags: &[String], argv: Option<&[String]>) -> ToolDescriptor {
        let mut params = Vec::new();
        for resource in &self.resources {
            params.push(PermissionParamSpec::Path {
                name: resource.param.clone(),
                access: resource.access.clone(),
            });
        }
        if let Some(name) = &self.command_param {
            params.push(PermissionParamSpec::ShellCommand { name: name.clone() });
        }
        if let Action::Command(command) = &self.action {
            let args = match (&command.args, argv) {
                (Args::Static(args), _) => Some(args.clone()),
                (Args::Function, Some(argv)) => Some(argv.to_vec()),
                (Args::Function, None) => None,
            };
            params.push(match args {
                Some(args) => PermissionParamSpec::Process {
                    program: command.program.clone(),
                    args,
                },
                // The arguments depend on the input and are not known yet.
                // The program alone is what a request describes until they
                // are: `descriptor_for` makes the full one before any call
                // is judged.
                None => PermissionParamSpec::Process {
                    program: command.program.clone(),
                    args: Vec::new(),
                },
            });
        }
        if let Some(effect) = self.default_effect {
            params.push(PermissionParamSpec::DefaultEffect { effect });
        }
        if !tags.is_empty() {
            params.push(PermissionParamSpec::Tags {
                tags: tags.to_vec(),
            });
        }
        ToolDescriptor {
            name: self.name.clone(),
            description: self.description.clone(),
            input_schema: self.input_schema.clone(),
            category: self.category,
            permission: ToolPermissionSpec {
                category: self.category,
                params,
            },
            concurrency: self.concurrency,
        }
    }
}

#[derive(Default)]
struct Permission {
    category: Option<ToolCategory>,
    resources: Vec<PathResource>,
    command_param: Option<String>,
    default_effect: Option<ToolEffect>,
}

fn parse_permission(value: &Value, schema: &Value, is_command: bool) -> Result<Permission, String> {
    let Some(map) = value.as_object() else {
        return Err("permission: must be a table".to_string());
    };
    for key in map.keys() {
        if !["category", "resources", "command", "default_effect"].contains(&key.as_str()) {
            return Err(format!(
                "permission: unknown key {key:?} (known: category, resources, command, default_effect)"
            ));
        }
    }
    let mut permission = Permission::default();
    if let Some(value) = map.get("category") {
        permission.category = Some(match value.as_str() {
            Some("read") => ToolCategory::Read,
            Some("write") => ToolCategory::Write,
            Some("execute") => ToolCategory::Execute,
            Some("network") => ToolCategory::Network,
            Some("other") => ToolCategory::Other,
            _ => {
                return Err(
                    "permission.category: must be read, write, execute, network or other"
                        .to_string(),
                );
            }
        });
    }
    if let Some(value) = map.get("resources") {
        let list = list(value, "permission.resources")?;
        for (index, item) in list.iter().enumerate() {
            let at = format!("permission.resources[{}]", index + 1);
            let Some(item) = item.as_object() else {
                return Err(format!("{at}: must be a table"));
            };
            for key in item.keys() {
                if !["kind", "param", "access"].contains(&key.as_str()) {
                    return Err(format!(
                        "{at}: unknown key {key:?} (known: kind, param, access)"
                    ));
                }
            }
            if item.get("kind").and_then(Value::as_str) != Some("path") {
                return Err(format!("{at}.kind: must be \"path\""));
            }
            let param = string(item, "param").map_err(|e| format!("{at}.{e}"))?;
            string_property(schema, &param).map_err(|e| format!("{at}.param: {e}"))?;
            let access = match item.get("access").and_then(Value::as_str) {
                Some(access @ ("read" | "write")) => access.to_string(),
                _ => return Err(format!("{at}.access: must be \"read\" or \"write\"")),
            };
            permission.resources.push(PathResource { param, access });
        }
    }
    if let Some(value) = map.get("command") {
        if is_command {
            return Err(
                "permission.command: a tool with a command is judged by its program and \
                 arguments"
                    .to_string(),
            );
        }
        let Some(item) = value.as_object() else {
            return Err("permission.command: must be a table".to_string());
        };
        for key in item.keys() {
            if key != "param" {
                return Err(format!(
                    "permission.command: unknown key {key:?} (known: param)"
                ));
            }
        }
        let param = string(item, "param").map_err(|e| format!("permission.command.{e}"))?;
        string_property(schema, &param).map_err(|e| format!("permission.command.param: {e}"))?;
        permission.command_param = Some(param);
    }
    if let Some(value) = map.get("default_effect") {
        permission.default_effect = Some(match value.as_str() {
            Some("allow") => ToolEffect::Allow,
            Some("ask") => ToolEffect::Ask,
            _ => return Err("permission.default_effect: must be \"allow\" or \"ask\"".to_string()),
        });
    }
    Ok(permission)
}

fn parse_command(value: &Value, fns: LuaFns, schema: &Value) -> Result<CommandSpec, String> {
    let Some(map) = value.as_object() else {
        return Err("command: must be a table".to_string());
    };
    for key in map.keys() {
        if !["program", "args", "env", "stdin_param"].contains(&key.as_str()) {
            return Err(format!(
                "command: unknown key {key:?} (known: program, args, env, stdin_param)"
            ));
        }
    }
    let program = string(map, "program").map_err(|e| format!("command.{e}"))?;
    if program.is_empty() {
        return Err("command.program: must not be empty".to_string());
    }
    let args = match (map.get("args"), fns.args) {
        (Some(_), true) => return Err("command.args: given twice".to_string()),
        (None, true) => Args::Function,
        (None, false) => Args::Static(Vec::new()),
        (Some(value), false) => {
            let mut words = Vec::new();
            for (index, word) in list(value, "command.args")?.iter().enumerate() {
                let Some(word) = word.as_str() else {
                    return Err(format!("command.args[{}]: must be a string", index + 1));
                };
                words.push(word.to_string());
            }
            Args::Static(words)
        }
    };
    let mut env = BTreeMap::new();
    if let Some(value) = map.get("env") {
        let Some(vars) = value.as_object() else {
            return Err("command.env: must be a table of strings".to_string());
        };
        for (name, value) in vars {
            let Some(value) = value.as_str() else {
                return Err(format!("command.env.{name}: must be a string"));
            };
            if name.is_empty() || name.contains('=') || name.contains('\0') {
                return Err(format!("command.env: {name:?} is not a variable name"));
            }
            env.insert(name.clone(), value.to_string());
        }
    }
    let stdin_param = if map.contains_key("stdin_param") {
        let name = string(map, "stdin_param").map_err(|e| format!("command.{e}"))?;
        string_property(schema, &name).map_err(|e| format!("command.stdin_param: {e}"))?;
        Some(name)
    } else {
        None
    };
    Ok(CommandSpec {
        program,
        args,
        env,
        stdin_param,
    })
}

/// A list from Lua: an array, or the empty table Lua cannot tell from `{}`.
fn list<'a>(value: &'a Value, at: &str) -> Result<&'a [Value], String> {
    match value {
        Value::Array(items) => Ok(items),
        Value::Object(map) if map.is_empty() => Ok(&[]),
        _ => Err(format!("{at}: must be a list")),
    }
}

fn string(map: &Map<String, Value>, key: &str) -> Result<String, String> {
    match map.get(key) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(format!("{key}: must be a string")),
        None => Err(format!("{key}: required")),
    }
}

fn whole(value: &Value, key: &str, min: u64, max: u64) -> Result<u64, String> {
    match value.as_u64() {
        Some(n) if (min..=max).contains(&n) => Ok(n),
        _ => Err(format!("{key}: must be a whole number from {min} to {max}")),
    }
}

/// `param` names a string property of the root schema.
fn string_property(schema: &Value, param: &str) -> Result<(), String> {
    let kind = schema
        .get("properties")
        .and_then(|properties| properties.get(param))
        .and_then(|property| property.get("type"))
        .and_then(Value::as_str);
    match kind {
        Some("string") => Ok(()),
        Some(other) => Err(format!(
            "{param:?} is a {other} property of input_schema, not a string"
        )),
        None => Err(format!("{param:?} is not a property of input_schema")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run_spec() -> Value {
        json!({
            "name": "note",
            "description": "Keep a note.",
            "input_schema": {
                "type": "object",
                "properties": {"path": {"type": "string"}, "line": {"type": "string"}},
                "required": ["path"]
            },
        })
    }

    fn run() -> LuaFns {
        LuaFns {
            run: true,
            args: false,
        }
    }

    #[test]
    fn a_run_tool_reads_with_its_defaults() {
        let spec = ToolSpec::parse(&run_spec(), run()).unwrap();
        assert_eq!(spec.action, Action::Run);
        assert_eq!(spec.category, ToolCategory::Other);
        assert_eq!(spec.concurrency, Concurrency::Exclusive);
        assert_eq!(spec.timeout, RUN_TIMEOUT);
        assert_eq!(spec.max_output_bytes, None);
        assert!(!spec.replace);
    }

    #[test]
    fn a_command_tool_reads_with_its_defaults() {
        let mut value = run_spec();
        value["command"] = json!({"program": "echo", "args": ["hi"], "env": {"A": "1"}});
        let spec = ToolSpec::parse(&value, LuaFns::default()).unwrap();
        let Action::Command(command) = &spec.action else {
            panic!("a command");
        };
        assert_eq!(command.program, "echo");
        assert_eq!(command.args, Args::Static(vec!["hi".to_string()]));
        assert_eq!(command.env["A"], "1");
        assert_eq!(spec.category, ToolCategory::Execute);
        assert_eq!(spec.timeout, COMMAND_TIMEOUT);
        assert_eq!(spec.max_output_bytes, Some(COMMAND_OUTPUT_BYTES));
        assert!(spec.nonzero_is_error);
    }

    #[test]
    fn process_stdin_is_an_explicit_string_input() {
        let mut value = run_spec();
        value["command"] = json!({"program":"cat","stdin_param":"line"});
        let spec = ToolSpec::parse(&value, LuaFns::default()).unwrap();
        let Action::Command(command) = spec.action else {
            panic!("a command")
        };
        assert_eq!(command.stdin_param.as_deref(), Some("line"));
        value["command"]["stdin_param"] = json!("missing");
        assert!(
            ToolSpec::parse(&value, LuaFns::default())
                .unwrap_err()
                .contains("command.stdin_param")
        );
    }

    #[test]
    fn a_function_for_args_reads_as_function_args() {
        let mut value = run_spec();
        value["command"] = json!({"program": "echo"});
        let spec = ToolSpec::parse(
            &value,
            LuaFns {
                run: false,
                args: true,
            },
        )
        .unwrap();
        let Action::Command(command) = &spec.action else {
            panic!("a command");
        };
        assert_eq!(command.args, Args::Function);
    }

    /// A change to the spec of a case, what the Lua table held, and the text
    /// the error holds.
    type Case = (Box<dyn Fn(&mut Value)>, LuaFns, &'static str);

    #[test]
    fn each_mistake_names_its_field() {
        let cases: Vec<Case> = vec![
            (
                Box::new(|v| v["colour"] = json!("red")),
                run(),
                "unknown key \"colour\"",
            ),
            (Box::new(|v| v["name"] = json!("a b")), run(), "name"),
            (Box::new(|v| v["name"] = json!("mcp__x__y")), run(), "mcp__"),
            (
                Box::new(|v| v["description"] = json!("  ")),
                run(),
                "description: must not be empty",
            ),
            (
                Box::new(|v| {
                    v.as_object_mut().unwrap().remove("input_schema");
                }),
                run(),
                "input_schema: required",
            ),
            (
                Box::new(|v| v["input_schema"]["properties"]["path"]["oneOf"] = json!([])),
                run(),
                "oneOf",
            ),
            (
                Box::new(|v| v["command"] = json!({"program": "ls"})),
                run(),
                "run or command, never both",
            ),
            (Box::new(|_| {}), LuaFns::default(), "needs run or command"),
            (
                Box::new(|v| v["command"] = json!({"program": ""})),
                LuaFns::default(),
                "command.program",
            ),
            (
                Box::new(|v| v["command"] = json!({"program": "ls", "shell": true})),
                LuaFns::default(),
                "command: unknown key \"shell\"",
            ),
            (
                Box::new(|v| v["command"] = json!({"program": "ls", "args": [1]})),
                LuaFns::default(),
                "command.args[1]",
            ),
            (
                Box::new(|v| v["concurrency"] = json!("many")),
                run(),
                "concurrency",
            ),
            (
                Box::new(|v| v["timeout_ms"] = json!(0)),
                run(),
                "timeout_ms",
            ),
            (
                Box::new(|v| v["max_output_bytes"] = json!(-1)),
                run(),
                "max_output_bytes",
            ),
            (
                Box::new(|v| v["nonzero_is_error"] = json!(false)),
                run(),
                "only for a tool with a command",
            ),
            (
                Box::new(|v| v["permission"] = json!({"category": "fs"})),
                run(),
                "permission.category",
            ),
            (
                Box::new(|v| v["permission"] = json!({"default_effect": "deny"})),
                run(),
                "permission.default_effect",
            ),
            (
                Box::new(|v| v["permission"] = json!({"mode": "x"})),
                run(),
                "permission: unknown key \"mode\"",
            ),
        ];
        for (change, fns, expected) in cases {
            let mut value = run_spec();
            change(&mut value);
            let error = ToolSpec::parse(&value, fns).unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[test]
    fn permission_resources_name_string_properties_of_the_schema() {
        let mut value = run_spec();
        value["permission"] = json!({
            "category": "write",
            "resources": [{"kind": "path", "param": "path", "access": "write"}],
            "command": {"param": "line"},
            "default_effect": "ask",
        });
        let spec = ToolSpec::parse(&value, run()).unwrap();
        assert_eq!(spec.category, ToolCategory::Write);
        assert_eq!(
            spec.resources,
            vec![PathResource {
                param: "path".into(),
                access: "write".into()
            }]
        );
        assert_eq!(spec.command_param.as_deref(), Some("line"));
        assert_eq!(spec.default_effect, Some(ToolEffect::Ask));

        for (permission, expected) in [
            (
                json!({"resources": [{"kind": "path", "param": "ghost", "access": "read"}]}),
                "permission.resources[1].param: \"ghost\" is not a property",
            ),
            (
                json!({"resources": [{"kind": "url", "param": "path", "access": "read"}]}),
                "permission.resources[1].kind",
            ),
            (
                json!({"resources": [{"kind": "path", "param": "path", "access": "delete"}]}),
                "permission.resources[1].access",
            ),
            (
                json!({"command": {"param": "ghost"}}),
                "permission.command.param",
            ),
        ] {
            let mut value = run_spec();
            value["permission"] = permission;
            let error = ToolSpec::parse(&value, run()).unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[test]
    fn a_command_tool_takes_no_shell_command_param() {
        let mut value = run_spec();
        value["command"] = json!({"program": "ls"});
        value["permission"] = json!({"command": {"param": "line"}});
        let error = ToolSpec::parse(&value, LuaFns::default()).unwrap_err();
        assert!(error.contains("judged by its program"), "{error}");
    }

    #[test]
    fn empty_lua_tables_read_as_empty_lists() {
        let mut value = run_spec();
        value["input_schema"]["required"] = json!({});
        value["command"] = json!({"program": "ls", "args": {}});
        let spec = ToolSpec::parse(&value, LuaFns::default()).unwrap();
        assert_eq!(spec.input_schema["required"], json!([]));
        let Action::Command(command) = spec.action else {
            panic!("a command");
        };
        assert_eq!(command.args, Args::Static(Vec::new()));
    }

    #[test]
    fn the_descriptor_carries_the_gate_facts() {
        let mut value = run_spec();
        value["command"] = json!({"program": "git", "args": ["status"]});
        value["permission"] = json!({
            "category": "read",
            "resources": [{"kind": "path", "param": "path", "access": "read"}],
            "default_effect": "allow",
        });
        let spec = ToolSpec::parse(&value, LuaFns::default()).unwrap();
        let tags = vec!["tool:plugin".to_string(), "plugin:git".to_string()];
        let descriptor = spec.descriptor(&tags, None);
        assert_eq!(descriptor.name, "note");
        assert!(matches!(descriptor.category, ToolCategory::Read));
        let params = &descriptor.permission.params;
        assert!(params.iter().any(|p| matches!(
            p,
            PermissionParamSpec::Process { program, args }
                if program == "git" && args == &["status".to_string()]
        )));
        assert!(params.iter().any(|p| matches!(
            p,
            PermissionParamSpec::DefaultEffect {
                effect: ToolEffect::Allow
            }
        )));
        assert!(
            params
                .iter()
                .any(|p| matches!(p, PermissionParamSpec::Tags { tags: t } if t == &tags))
        );
        assert!(params.iter().any(
            |p| matches!(p, PermissionParamSpec::Path { name, access } if name == "path" && access == "read")
        ));
    }

    #[test]
    fn function_arguments_enter_the_descriptor_when_known() {
        let mut value = run_spec();
        value["command"] = json!({"program": "git"});
        let spec = ToolSpec::parse(
            &value,
            LuaFns {
                run: false,
                args: true,
            },
        )
        .unwrap();
        let argv = vec!["push".to_string(), "--force".to_string()];
        let descriptor = spec.descriptor(&[], Some(&argv));
        assert!(descriptor.permission.params.iter().any(|p| matches!(
            p,
            PermissionParamSpec::Process { args, .. } if args == &argv
        )));
    }
}
