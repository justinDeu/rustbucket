//! The one bridge between Lua values and JSON, on mlua's serde support.
//!
//! Three hand-written converters used to do this job, and they disagreed at
//! the edges: JSON `null` became Lua `nil` in hook contexts, so object keys
//! vanished and arrays got holes (`maps/lua-daemon.md` defect 14). What this
//! module pins:
//!
//! - JSON `null` crosses as `rb.json.null` in both directions ([`to_lua`],
//!   [`from_lua`]). The sentinel is a truthy light userdata, so a script
//!   tells an absent key from a null one. A key with a null value stays in
//!   the table. An array keeps its null elements.
//! - Lua `nil` becomes `null` at the top and in an array slot. A table key
//!   with a `nil` value is absent, as Lua cannot hold it.
//! - An array from JSON carries the array marker, so `[]` stays `[]` on the
//!   way back. An empty table that has no marker is `{}`. `rb.json.array`
//!   marks a table.
//! - A table with array items and other keys (a mixed table), an array with
//!   holes, a key that is neither a string nor a positive integer, a function,
//!   a thread, a userdata, a recursive table and a table nested deeper than
//!   [`MAX_DEPTH`], and a table whose shared parts expand to more than
//!   [`MAX_NODES`] values (a table referenced many times is written out at
//!   each reference) are errors that name the problem. An unmarked table with
//!   only string keys is an object, and an empty one is `{}`.
//! - Object keys are sorted, so the output is stable.
//! - NaN and infinity become `null`, as `serde_json` does for a float it
//!   cannot hold.
//!
//! [`to_lua_plain`] is for data the host builds for its own scripts, where
//! absence is the contract: the UI snapshot serializes every `None` as
//! `null`, and stdlib code tests such a field by truthiness. It turns `null`
//! into `nil` and adds no array marker.

use mlua::serde::SerializeOptions;
use mlua::{Lua, LuaSerdeExt, Value};

/// The deepest table [`from_lua`] accepts. serde_json refuses documents
/// nested past 128 levels when it parses them, and a deeper table would
/// recurse on the Rust stack.
pub const MAX_DEPTH: usize = 128;

/// The most values [`from_lua`] walks again. JSON has no sharing, so a table
/// that many entries point at is written out at every reference: a chain of
/// 40 tables that each hold the next one twice is 2^40 values. The first walk
/// of a table is free, so a big plain table passes. Each later walk of it, at
/// another reference, counts every value in it, and the conversion stops at
/// the cap before it starts.
pub const MAX_NODES: usize = 1_000_000;

const TO_LUA: SerializeOptions = SerializeOptions::new()
    .set_array_metatable(true)
    .serialize_none_to_null(true)
    .serialize_unit_to_null(true);

const TO_LUA_PLAIN: SerializeOptions = SerializeOptions::new()
    .set_array_metatable(false)
    .serialize_none_to_null(false)
    .serialize_unit_to_null(false);

/// The `rb.json.null` sentinel.
pub fn null(lua: &Lua) -> Value {
    lua.null()
}

/// JSON to a Lua value, `null` as `rb.json.null`.
pub fn to_lua(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    lua.to_value_with(value, TO_LUA)
}

/// A Rust value to the Lua value [`to_lua`] makes of its JSON, without the
/// JSON tree in between. The two agree for data whose map keys are strings
/// and whose floats are finite: past those, `serde_json` makes a key a string
/// and a NaN `null` where mlua keeps them. Hook contexts are such data, and
/// `rb-script`'s hook tests pin what a script sees of them.
pub fn ser_to_lua<T: serde::Serialize + ?Sized>(lua: &Lua, value: &T) -> mlua::Result<Value> {
    lua.to_value_with(value, TO_LUA)
}

/// JSON to a Lua value for the host's own scripts: `null` as `nil`, no array
/// marker. See the module comment.
pub fn to_lua_plain(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    lua.to_value_with(value, TO_LUA_PLAIN)
}

/// A Lua value to JSON.
///
/// mlua decides between an array and an object by the table's length, which
/// would drop the string keys of a mixed table and the tail of a sparse one
/// without a word. [`validate`] looks at every table first and refuses what
/// has no JSON form, so the conversion that follows loses nothing. A table
/// with the array marker is held to the same rules: its string keys are an
/// error and not silently left out.
pub fn from_lua(value: &Value) -> mlua::Result<serde_json::Value> {
    validate(value, &mut Vec::new(), &mut Walk::default(), false)?;
    let serializable = value
        .to_serializable()
        .deny_unsupported_types(true)
        .deny_recursive_tables(true)
        .sort_keys(true)
        .encode_empty_tables_as_array(false)
        .detect_mixed_tables(false);
    serde_json::to_value(serializable).map_err(|e| mlua::Error::SerializeError(e.to_string()))
}

fn refuse(reason: &str) -> mlua::Error {
    mlua::Error::SerializeError(reason.to_string())
}

/// Check the tables of `value`: nesting, cycles, and that each is an array, an
/// object or empty. `path` holds the tables being walked, to find a cycle.
/// What a walk has seen: the tables already walked once, and how many values
/// were walked again at a repeated reference.
#[derive(Default)]
struct Walk {
    seen: std::collections::HashSet<usize>,
    repeated: usize,
}

fn validate(
    value: &Value,
    path: &mut Vec<usize>,
    walk: &mut Walk,
    repeating: bool,
) -> mlua::Result<()> {
    if repeating {
        walk.repeated += 1;
        if walk.repeated > MAX_NODES {
            return Err(refuse(&format!(
                "table expands to more than {MAX_NODES} values: a table that is referenced \
                 several times is written out at each reference"
            )));
        }
    }
    let table = match value {
        Value::Table(table) => table,
        Value::String(text) if text.to_str().is_err() => {
            return Err(refuse("a string that is not UTF-8 has no JSON form"));
        }
        _ => return Ok(()),
    };
    let id = table.to_pointer() as usize;
    if path.contains(&id) {
        return Err(refuse("recursive table"));
    }
    // A table met again is walked again, and everything in it counts.
    let repeating = repeating || !walk.seen.insert(id);
    if path.len() >= MAX_DEPTH {
        return Err(refuse(&format!(
            "table nested deeper than {MAX_DEPTH} levels"
        )));
    }
    let mut integers = 0usize;
    let mut largest = 0i64;
    let mut others = 0usize;
    path.push(id);
    for pair in table.pairs::<Value, Value>() {
        let (key, child) = pair?;
        match key {
            Value::Integer(index) if index >= 1 => {
                integers += 1;
                largest = largest.max(index);
            }
            Value::String(_) => {
                validate(&key, path, walk, repeating)?;
                others += 1;
            }
            _ => return Err(refuse("a table key must be a string or a positive integer")),
        }
        validate(&child, path, walk, repeating)?;
    }
    path.pop();
    if integers > 0 {
        if others > 0 {
            return Err(refuse(
                "a table with array items and other keys has no JSON form",
            ));
        }
        if integers as i64 != largest {
            return Err(refuse("an array with holes has no JSON form"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn eval(lua: &Lua, source: &str) -> Value {
        lua.load(source).eval().expect("lua")
    }

    fn round(lua: &Lua, source: &str) -> serde_json::Value {
        from_lua(&eval(lua, source)).expect("json")
    }

    #[test]
    fn null_crosses_as_the_sentinel_and_keeps_its_key() {
        let lua = Lua::new();
        let value = to_lua(&lua, &json!({"a": null, "b": [1, null, 3]})).unwrap();
        lua.globals().set("v", value).unwrap();
        lua.globals().set("null", null(&lua)).unwrap();
        lua.load(
            r#"
            assert(v.a == null, "a is the sentinel")
            assert(v.a ~= nil, "the key is there")
            assert(v.b[2] == null and #v.b == 3, "the array has no hole")
            local n = 0
            for _ in pairs(v) do n = n + 1 end
            assert(n == 2)
            "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn the_sentinel_comes_back_as_null() {
        let lua = Lua::new();
        lua.globals().set("null", null(&lua)).unwrap();
        assert_eq!(
            round(&lua, "return { a = null, b = { 1, null, 3 } }"),
            json!({"a": null, "b": [1, null, 3]})
        );
        assert_eq!(round(&lua, "return null"), json!(null));
    }

    #[test]
    fn nil_is_null_at_the_top_and_absent_in_a_table() {
        let lua = Lua::new();
        assert_eq!(round(&lua, "return nil"), json!(null));
        assert_eq!(round(&lua, "return { a = nil, b = 1 }"), json!({"b": 1}));
    }

    #[test]
    fn a_json_round_trip_through_lua_is_lossless_for_every_null_shape() {
        let lua = Lua::new();
        for doc in [
            json!(null),
            json!({"a": null}),
            json!([null]),
            json!([null, null]),
            json!({"a": [null, {"b": null}], "c": []}),
            json!({"empty": {}, "list": []}),
            json!([[], {}, [[]], [{}]]),
            json!({"s": "x", "i": 1, "f": 1.5, "t": true, "n": null}),
        ] {
            let lua_value = to_lua(&lua, &doc).unwrap();
            assert_eq!(from_lua(&lua_value).unwrap(), doc, "{doc}");
        }
    }

    #[test]
    fn an_array_from_json_keeps_its_marker_and_an_empty_table_is_an_object() {
        let lua = Lua::new();
        let empty_array = to_lua(&lua, &json!([])).unwrap();
        assert_eq!(from_lua(&empty_array).unwrap(), json!([]));
        assert_eq!(round(&lua, "return {}"), json!({}));
        lua.globals().set("mark", lua.array_metatable()).unwrap();
        assert_eq!(round(&lua, "return setmetatable({}, mark)"), json!([]));
    }

    #[test]
    fn plain_conversion_drops_null_and_marks_no_array() {
        let lua = Lua::new();
        let value = to_lua_plain(&lua, &json!({"a": null, "b": [1, null, 3], "c": []})).unwrap();
        lua.globals().set("v", value).unwrap();
        lua.load(
            r#"
            assert(v.a == nil)
            assert(v.b[1] == 1 and v.b[2] == nil and v.b[3] == 3)
            assert(getmetatable(v.c) == nil)
            "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn numbers_keep_their_kind() {
        let lua = Lua::new();
        let value = to_lua(
            &lua,
            &json!({"i": 3, "f": 3.5, "big": 9007199254740993_i64}),
        )
        .unwrap();
        lua.globals().set("v", value).unwrap();
        lua.load(
            r#"
            assert(math.type(v.i) == "integer")
            assert(math.type(v.f) == "float")
            assert(v.big == 9007199254740993)
            "#,
        )
        .exec()
        .unwrap();
        assert_eq!(
            round(&lua, "return { i = 3, f = 3.5 }"),
            json!({"i": 3, "f": 3.5})
        );
    }

    #[test]
    fn object_keys_come_out_sorted() {
        let lua = Lua::new();
        let value = round(&lua, "return { b = 1, a = 2, c = 3 }");
        let keys: Vec<&String> = value.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["a", "b", "c"]);
    }

    #[test]
    fn nan_and_infinity_become_null() {
        let lua = Lua::new();
        assert_eq!(
            round(&lua, "return { a = 0/0, b = 1/0, c = -1/0 }"),
            json!({"a": null, "b": null, "c": null})
        );
    }

    #[test]
    fn a_function_is_an_error_naming_its_type() {
        let lua = Lua::new();
        let err = from_lua(&eval(&lua, "return { f = print }")).unwrap_err();
        assert!(err.to_string().contains("function"), "{err}");
    }

    #[test]
    fn a_recursive_table_is_an_error() {
        let lua = Lua::new();
        let err = from_lua(&eval(&lua, "local t = {} t.self = t return t")).unwrap_err();
        assert!(err.to_string().contains("recursive"), "{err}");
    }

    #[test]
    fn a_table_nested_past_the_limit_is_an_error_and_not_a_stack_overflow() {
        let lua = Lua::new();
        let deep = eval(
            &lua,
            "local t = {} for _ = 1, 100000 do t = { t } end return t",
        );
        let err = from_lua(&deep).unwrap_err();
        assert!(err.to_string().contains("nested deeper"), "{err}");
        let fine = eval(
            &lua,
            "local t = {} for _ = 1, 100 do t = { t } end return t",
        );
        assert!(from_lua(&fine).is_ok());
    }

    #[test]
    fn a_shared_table_that_expands_exponentially_is_an_error_not_a_hang() {
        let lua = Lua::new();
        let shared = eval(
            &lua,
            "local t = { 1 } for _ = 1, 40 do t = { t, t } end return t",
        );
        let err = from_lua(&shared).unwrap_err();
        assert!(err.to_string().contains("more than 1000000"), "{err}");
        // Sharing that stays small converts, expanded.
        let small = eval(
            &lua,
            "local t = { 1 } for _ = 1, 10 do t = { t, t } end return t",
        );
        assert!(from_lua(&small).is_ok());
    }

    #[test]
    fn a_big_plain_table_is_not_sharing_and_converts() {
        let lua = Lua::new();
        let rows = eval(
            &lua,
            "local t = {} for i = 1, 20000 do t[i] = { id = i, name = 'row', tags = { 'a', 'b' } } end return t",
        );
        assert!(from_lua(&rows).is_ok());
        let wide = eval(
            &lua,
            "local t = {} for i = 1, 300000 do t[i] = i end return t",
        );
        assert!(from_lua(&wide).is_ok());
    }

    #[test]
    fn an_array_with_holes_is_an_error_and_a_marked_one_keeps_its_sequence() {
        let lua = Lua::new();
        let err = from_lua(&eval(&lua, "return { [1] = 'a', [3] = 'c' }")).unwrap_err();
        assert!(err.to_string().contains("holes"), "{err}");
        let err = from_lua(&eval(&lua, "return { [0] = 'a' }")).unwrap_err();
        assert!(err.to_string().contains("key"), "{err}");
        let err = from_lua(&eval(&lua, "return { [true] = 1 }")).unwrap_err();
        assert!(err.to_string().contains("key"), "{err}");
    }

    #[test]
    fn a_mixed_table_names_the_problem() {
        let lua = Lua::new();
        let err = from_lua(&eval(&lua, "return { 1, 2, x = 3 }")).unwrap_err();
        assert!(err.to_string().contains("other keys"), "{err}");
        lua.globals().set("mark", lua.array_metatable()).unwrap();
        // The array marker does not excuse the extra key.
        let err = from_lua(&eval(&lua, "return setmetatable({ 1, 2, x = 3 }, mark)")).unwrap_err();
        assert!(err.to_string().contains("other keys"), "{err}");
    }

    #[test]
    fn strings_are_utf8_text() {
        let lua = Lua::new();
        assert_eq!(round(&lua, "return 'héllo ✓'"), json!("héllo ✓"));
        assert!(from_lua(&eval(&lua, "return '\\255'")).is_err());
    }
}
