//! Plugin options with functions in them, across the Lua/JSON boundary.
//!
//! A plugin's options can hold Lua functions (`note_id_func`, a map of
//! substitution functions). A function has no JSON form and cannot leave
//! its VM, so the option maps of the host are JSON in which each function is
//! the marker `{"$rb_fn": id}` ([`FN_KEY`]), and the VM keeps the functions
//! in a table of its Lua registry. [`lua_to_opts`] turns a Lua value into
//! such JSON, [`opts_to_lua`] turns it back. What goes to another VM or a
//! client is the public form, which has no markers (see
//! [`crate::plugin_options::public_split`]).

use crate::json;
use crate::plugin_options::{FN_KEY, is_fn};
use mlua::{Lua, Table, Value};
use serde_json::Value as Json;
use std::collections::{HashMap, HashSet};

const REGISTRY: &str = "rb.opt_fns";
const NONCE: &str = "rb.opt_nonce";
const MAX_DEPTH: usize = 64;

fn store(lua: &Lua) -> mlua::Result<Table> {
    if let Ok(table) = lua.named_registry_value::<Table>(REGISTRY) {
        return Ok(table);
    }
    let table = lua.create_table()?;
    lua.set_named_registry_value(REGISTRY, table.clone())?;
    Ok(table)
}

/// The VM's nonce: a marker made in another VM, or typed by hand, carries
/// another one and resolves to nothing.
fn nonce(lua: &Lua) -> mlua::Result<String> {
    if let Ok(nonce) = lua.named_registry_value::<String>(NONCE) {
        return Ok(nonce);
    }
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(std::process::id() as u64);
    let nonce = format!("{:016x}", hasher.finish());
    lua.set_named_registry_value(NONCE, nonce.clone())?;
    Ok(nonce)
}

/// A Lua value as option JSON, each function a marker. The functions wait in
/// the VM for [`opts_to_lua`]. A table that holds the marker key itself is
/// an error, and so is a cycle.
pub fn lua_to_opts(lua: &Lua, value: &Value) -> mlua::Result<Json> {
    let mut seen = HashSet::new();
    let holds = match value {
        Value::Function(_) => true,
        Value::Table(table) => scan(table, &mut seen, 0)?,
        _ => false,
    };
    let copy = if holds {
        mark(
            lua,
            value,
            &mut Vec::new(),
            &mut HashMap::new(),
            &nonce(lua)?,
        )?
    } else {
        value.clone()
    };
    json::from_lua(&copy)
}

/// Whether `table` holds a function, anywhere below. Each table is walked
/// once, so a cycle or a shared table costs nothing more. The marker key is
/// reserved.
fn scan(table: &Table, seen: &mut HashSet<usize>, depth: usize) -> mlua::Result<bool> {
    if depth > MAX_DEPTH || !seen.insert(table.to_pointer() as usize) {
        return Ok(false);
    }
    let mut found = false;
    for pair in table.pairs::<Value, Value>() {
        let (key, inner) = pair?;
        if let Value::String(name) = &key
            && name.as_bytes() == FN_KEY.as_bytes()
        {
            return Err(mlua::Error::SerializeError(format!(
                "the key {FN_KEY:?} is reserved"
            )));
        }
        match inner {
            Value::Function(_) => found = true,
            Value::Table(inner) => found |= scan(&inner, seen, depth + 1)?,
            _ => {}
        }
    }
    Ok(found)
}

/// `value` with each function swapped for a marker table. A table that is
/// being copied further up (a cycle) is returned as it is, which `from_lua`
/// then refuses as recursive.
fn mark(
    lua: &Lua,
    value: &Value,
    path: &mut Vec<usize>,
    done: &mut HashMap<usize, Value>,
    nonce: &str,
) -> mlua::Result<Value> {
    match value {
        Value::Function(function) => {
            let store = store(lua)?;
            let id = store.raw_len() + 1;
            store.raw_set(id, function.clone())?;
            let marker = lua.create_table()?;
            marker.raw_set(FN_KEY, format!("{nonce}:{id}"))?;
            Ok(Value::Table(marker))
        }
        Value::Table(table) => {
            let id = table.to_pointer() as usize;
            if path.contains(&id) || path.len() > MAX_DEPTH {
                return Ok(value.clone());
            }
            if let Some(copy) = done.get(&id) {
                return Ok(copy.clone());
            }
            path.push(id);
            let copy = lua.create_table()?;
            for pair in table.pairs::<Value, Value>() {
                let (key, inner) = pair?;
                copy.raw_set(key, mark(lua, &inner, path, done, nonce)?)?;
            }
            path.pop();
            let copy = Value::Table(copy);
            done.insert(id, copy.clone());
            Ok(copy)
        }
        other => Ok(other.clone()),
    }
}

/// Option JSON as a Lua value for plugin code: `null` is `nil`, and each
/// marker is the function it stands for. A marker this VM has no function
/// for is left out.
pub fn opts_to_lua(lua: &Lua, value: &Json) -> mlua::Result<Value> {
    let plain = json::to_lua_plain(lua, value)?;
    if has_marker(value) {
        let store = store(lua)?;
        let nonce = nonce(lua)?;
        if let Value::Table(table) = &plain {
            fill(&store, &nonce, table, 0)?;
        }
    }
    Ok(plain)
}

fn has_marker(value: &Json) -> bool {
    is_fn(value)
        || match value {
            Json::Object(map) => map.values().any(has_marker),
            Json::Array(list) => list.iter().any(has_marker),
            _ => false,
        }
}

/// The id of a marker table: exactly the marker key, with this VM's nonce.
fn marker_id(table: &Table, nonce: &str) -> Option<Option<i64>> {
    let mut keys = 0;
    for pair in table.pairs::<Value, Value>() {
        pair.ok()?;
        keys += 1;
    }
    if keys != 1 {
        return None;
    }
    let Value::String(text) = table.raw_get::<Value>(FN_KEY).ok()? else {
        return None;
    };
    let text = text.to_str().ok()?;
    // A marker: `Some`, resolving only with this VM's nonce.
    Some(
        text.strip_prefix(nonce)
            .and_then(|rest| rest.strip_prefix(':'))
            .and_then(|id| id.parse().ok()),
    )
}

fn fill(store: &Table, nonce: &str, table: &Table, depth: usize) -> mlua::Result<()> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    let mut swaps: Vec<(Value, Option<Value>)> = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        let (key, inner) = pair?;
        if let Value::Table(inner) = inner {
            match marker_id(&inner, nonce) {
                Some(id) => {
                    let function = match id {
                        Some(id) => store.raw_get::<Value>(id)?,
                        None => Value::Nil,
                    };
                    swaps.push((key, (!function.is_nil()).then_some(function)));
                }
                None => fill(store, nonce, &inner, depth + 1)?,
            }
        }
    }
    for (key, function) in swaps {
        table.raw_set(key, function.unwrap_or(Value::Nil))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn functions_become_markers_and_come_back() {
        let lua = Lua::new();
        let value: Value = lua
            .load(
                r#"return { n = 1, nested = { f = function() return 7 end, list = { 1, 2 } },
                            fns = { a = function() return "a" end } }"#,
            )
            .eval()
            .unwrap();
        let data = lua_to_opts(&lua, &value).unwrap();
        assert!(is_fn(&data["nested"]["f"]), "{data}");
        assert_eq!(data["nested"]["list"], json!([1, 2]));
        let back = opts_to_lua(&lua, &data).unwrap();
        let Value::Table(back) = back else { panic!() };
        let nested: Table = back.get("nested").unwrap();
        let f: mlua::Function = nested.get("f").unwrap();
        assert_eq!(f.call::<i64>(()).unwrap(), 7);
        let fns: Table = back.get("fns").unwrap();
        let a: mlua::Function = fns.get("a").unwrap();
        assert_eq!(a.call::<String>(()).unwrap(), "a");
    }

    #[test]
    fn a_marker_from_another_vm_or_without_the_nonce_is_left_out() {
        let a = Lua::new();
        let b = Lua::new();
        let value: Value = a
            .load("return { f = function() return 1 end }")
            .eval()
            .unwrap();
        let data = lua_to_opts(&a, &value).unwrap();
        assert!(is_fn(&data["f"]));
        // Another VM, whose store may hold an id of the same number.
        let other: Value = b
            .load("return { g = function() return 2 end }")
            .eval()
            .unwrap();
        lua_to_opts(&b, &other).unwrap();
        let Value::Table(table) = opts_to_lua(&b, &data).unwrap() else {
            panic!()
        };
        assert!(table.get::<Value>("f").unwrap().is_nil());
        // An id that is in use, with no nonce, or a wrong one.
        for forged in ["1", "x:1", ":1"] {
            let forged = json!({ "f": { FN_KEY: forged } });
            let Value::Table(table) = opts_to_lua(&b, &forged).unwrap() else {
                panic!()
            };
            assert!(table.get::<Value>("f").unwrap().is_nil(), "{forged}");
        }
    }

    #[test]
    fn a_user_table_with_the_marker_key_is_refused() {
        let lua = Lua::new();
        for source in [
            r#"return { [ "$rb_fn" ] = "1" }"#,
            r#"return { a = { ["$rb_fn"] = 1, f = function() end } }"#,
        ] {
            let value: Value = lua.load(source).eval().unwrap();
            let error = lua_to_opts(&lua, &value).unwrap_err().to_string();
            assert!(error.contains("reserved"), "{error}");
        }
    }

    #[test]
    fn a_cycle_is_a_clean_error_with_or_without_a_function_in_it() {
        let lua = Lua::new();
        for source in [
            "local t = {} t.a = t t.b = t return t",
            "local t = { f = function() end } t.a = t t.b = t return t",
            "local t = {} local u = { t = t } t.u = u t.v = u return t",
        ] {
            let value: Value = lua.load(source).eval().unwrap();
            let started = std::time::Instant::now();
            let error = lua_to_opts(&lua, &value).unwrap_err().to_string();
            assert!(error.contains("recursive"), "{source}: {error}");
            assert!(started.elapsed().as_secs() < 2);
        }
    }
}
