//! JSON values as Lua source, for tests that feed a value to a Lua line.

use serde_json::{Map, Value};

/// What stands for a secret value in a line.
const REDACTED: &str = "<redacted: put it in secrets.json or the environment>";

/// Whether a field's name says it holds a secret.
fn looks_secret(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower == "authorization"
        || ["key", "token", "secret", "password"]
            .iter()
            .any(|word| lower.contains(word))
}

/// `value` as a Lua expression, with secret values redacted.
pub fn lua_source(value: &Value) -> String {
    lua(value)
}

fn lua(value: &Value) -> String {
    lua_in(value, false)
}

/// `value` as Lua. Under a field that looks secret, or inside an `env` or
/// `headers` map (`secret`), a string or a table is [`REDACTED`]. A number
/// or a boolean stays: `keep_recent_tokens = 8000` is no secret.
fn lua_in(value: &Value, secret: bool) -> String {
    match value {
        Value::Null => "rb.json.null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        _ if secret => lua_string(REDACTED),
        Value::String(s) => lua_string(s),
        Value::Array(items) if items.is_empty() => "{}".into(),
        Value::Array(items) => format!(
            "{{ {} }}",
            items
                .iter()
                .map(|item| lua_in(item, false))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) if map.is_empty() => "{}".into(),
        Value::Object(map) => format!(
            "{{ {} }}",
            map.iter()
                .map(|(key, value)| {
                    let value = match (key.to_ascii_lowercase().as_str(), value) {
                        ("env" | "headers", Value::Object(inner)) => redacted_map(inner),
                        _ => lua_in(value, looks_secret(key)),
                    };
                    format!("{} = {value}", lua_key(key))
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// An `env` or `headers` map: its names stay, every value is redacted.
fn redacted_map(map: &Map<String, Value>) -> String {
    if map.is_empty() {
        return "{}".into();
    }
    format!(
        "{{ {} }}",
        map.iter()
            .map(|(key, value)| format!("{} = {}", lua_key(key), lua_in(value, true)))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

const LUA_KEYWORDS: [&str; 22] = [
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in",
    "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

/// A table key: bare when it is a name, else in brackets.
fn lua_key(key: &str) -> String {
    let mut chars = key.chars();
    let name = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !LUA_KEYWORDS.contains(&key);
    if name {
        key.to_string()
    } else {
        format!("[{}]", lua_string(key))
    }
}

/// A Lua string literal of `s`. A byte that is not printable ASCII is a
/// decimal escape, so the literal is the same bytes in any Lua.
fn lua_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for byte in s.bytes() {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(byte as char),
            other => out.push_str(&format!("\\{other:03}")),
        }
    }
    out.push('"');
    out
}
