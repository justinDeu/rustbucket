//! Reading spec tables strictly (lua-api 0.2): an unknown key is an error
//! naming it, and a wrong type is an error naming the field.

use super::super::*;

fn fail(who: &str, reason: String) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{who}: {reason}"))
}

/// An error in the form every `rb` function raises: `<function>: <reason>`.
pub(in crate::lua) fn error(who: &str, reason: impl std::fmt::Display) -> mlua::Error {
    fail(who, reason.to_string())
}

/// Refuse a key of `table` that is not in `allowed`.
pub(in crate::lua) fn only_keys(table: &Table, who: &str, allowed: &[&str]) -> mlua::Result<()> {
    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair?;
        match key {
            Value::String(name) if allowed.contains(&&*name.to_str()?) => {}
            Value::String(name) => {
                return Err(fail(who, format!("unknown field '{}'", name.to_str()?)));
            }
            other => {
                return Err(fail(
                    who,
                    format!("keys must be strings, got a {} key", other.type_name()),
                ));
            }
        }
    }
    Ok(())
}

fn wrong(who: &str, key: &str, want: &str, got: &Value) -> mlua::Error {
    fail(
        who,
        format!("field '{key}' must be {want}, got {}", got.type_name()),
    )
}

pub(in crate::lua) fn string(table: &Table, who: &str, key: &str) -> mlua::Result<Option<String>> {
    match table.get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::String(s) => Ok(Some(s.to_str()?.to_string())),
        other => Err(wrong(who, key, "a string", &other)),
    }
}

pub(in crate::lua) fn boolean(table: &Table, who: &str, key: &str) -> mlua::Result<Option<bool>> {
    match table.get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::Boolean(b) => Ok(Some(b)),
        other => Err(wrong(who, key, "a boolean", &other)),
    }
}

pub(in crate::lua) fn integer(table: &Table, who: &str, key: &str) -> mlua::Result<Option<i64>> {
    match table.get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::Integer(i) => Ok(Some(i)),
        Value::Number(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => Ok(Some(n as i64)),
        other => Err(wrong(who, key, "an integer", &other)),
    }
}

pub(in crate::lua) fn function(
    table: &Table,
    who: &str,
    key: &str,
) -> mlua::Result<Option<mlua::Function>> {
    match table.get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::Function(f) => Ok(Some(f)),
        other => Err(wrong(who, key, "a function", &other)),
    }
}

pub(in crate::lua) fn table(table: &Table, who: &str, key: &str) -> mlua::Result<Option<Table>> {
    match table.get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::Table(t) => Ok(Some(t)),
        other => Err(wrong(who, key, "a table", &other)),
    }
}

/// `value` as a type name for a message.
pub(in crate::lua) fn describe(value: &Value) -> &'static str {
    value.type_name()
}
