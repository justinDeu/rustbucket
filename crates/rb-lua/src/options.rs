//! Host-registered hierarchical `rb.opt` objects, shared by both VMs.
//!
//! Register `permissions` or a nested object such as `ui.inspect`. Intermediate
//! nodes dispatch only registered paths; object reads are detached snapshots.
//! Mutating a snapshot does not persist: assign the containing object back.
//! Handlers own schema/grant validation and must validate the entire patch before
//! committing it. The dispatcher cannot roll back external host state.

use std::collections::BTreeMap;

use mlua::{Function, Lua, MetaMethod, Table, UserData, UserDataMethods, Value};

#[derive(Clone)]
struct Handler {
    get: Function,
    patch: Function,
}

#[derive(Default)]
struct Options(BTreeMap<String, Handler>);

#[derive(Clone)]
struct Node(String);

fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(format!("rb.opt: {}", message.into()))
}

impl Node {
    fn child(&self, key: &str) -> String {
        if self.0.is_empty() {
            key.into()
        } else {
            format!("{}.{key}", self.0)
        }
    }
}

impl UserData for Node {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, node, key: String| {
            let path = node.child(&key);
            let options = lua.app_data_ref::<Options>().expect("options installed");
            let handler = options.0.get(&path).cloned();
            let branch = options.0.keys().any(|p| p.starts_with(&format!("{path}.")));
            drop(options);
            if let Some(handler) = handler {
                let table = handler.get.call::<Table>(())?;
                return snapshot(lua, table).map(Value::Table);
            }
            if branch {
                return lua.create_userdata(Node(path)).map(Value::UserData);
            }
            Err(error(format!("unknown option {path:?}")))
        });
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |lua, node, (key, value): (String, Value)| {
                let path = node.child(&key);
                let handler = lua
                    .app_data_ref::<Options>()
                    .expect("options installed")
                    .0
                    .get(&path)
                    .cloned()
                    .ok_or_else(|| error(format!("unknown option {path:?}")))?;
                let Value::Table(table) = value else {
                    return Err(error(format!("rb.opt.{path} must be a table")));
                };
                // Never pass caller metatables or retained tables into host validation.
                handler.patch.call::<()>(snapshot(lua, table)?)
            },
        );
    }
}

// Copy tables without metatables so reads never expose retained host state or
// host methods. Preserve aliases and cycles rather than recursing indefinitely.
fn snapshot(lua: &Lua, table: Table) -> mlua::Result<Table> {
    fn copy(
        lua: &Lua,
        value: Value,
        seen: &mut BTreeMap<usize, Table>,
        depth: usize,
    ) -> mlua::Result<Value> {
        let Value::Table(table) = value else {
            return match value {
                Value::Nil
                | Value::Boolean(_)
                | Value::Integer(_)
                | Value::Number(_)
                | Value::String(_) => Ok(value),
                Value::LightUserData(p) if p.0.is_null() => Ok(value),
                _ => Err(error("option snapshots must contain only data")),
            };
        };
        let id = table.to_pointer() as usize;
        if let Some(copy) = seen.get(&id) {
            return Ok(Value::Table(copy.clone()));
        }
        if depth >= crate::json::MAX_DEPTH {
            return Err(error("option table nesting exceeds the supported depth"));
        }
        let result = lua.create_table()?;
        // Preserve only serde's data-only array marker, never caller methods.
        use mlua::LuaSerdeExt;
        if table.metatable().as_ref() == Some(&lua.array_metatable()) {
            result.set_metatable(Some(lua.array_metatable()))?;
        }
        seen.insert(id, result.clone());
        for pair in table.pairs::<Value, Value>() {
            let (key, value) = pair?;
            result.raw_set(
                copy(lua, key, seen, depth + 1)?,
                copy(lua, value, seen, depth + 1)?,
            )?;
        }
        Ok(Value::Table(result))
    }
    match copy(lua, Value::Table(table), &mut BTreeMap::new(), 0)? {
        Value::Table(table) => Ok(table),
        _ => unreachable!(),
    }
}

/// Register a namespace or nested object path (without `rb.opt.`) in this VM.
///
/// `get` returns the current object; the dispatcher deep-copies its data.
/// `patch` receives detached plain data. It must validate all known keys, types,
/// grants and limits before committing atomically. On error it must leave host
/// state unchanged; this dispatcher cannot undo a handler's external effects.
/// No Lua registration API is exposed. Duplicate/overlapping paths and an
/// existing foreign `rb.opt` are errors, never overwritten. Register nested
/// objects (e.g. `ui.inspect`) to enable assignment at that path; their parent
/// is a protected dispatcher, not an editable snapshot.
pub fn register<G, P>(lua: &Lua, path: &str, get: G, patch: P) -> mlua::Result<()>
where
    G: Fn(&Lua) -> mlua::Result<Table> + Send + 'static,
    P: Fn(&Lua, Table) -> mlua::Result<()> + Send + 'static,
{
    if path.is_empty()
        || path.split('.').any(|part| {
            part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    {
        return Err(error("invalid option path"));
    }
    let rb = crate::rb_table(lua)?;
    if lua.app_data_ref::<Options>().is_none() {
        if !matches!(rb.raw_get::<Value>("opt")?, Value::Nil) {
            return Err(error("rb.opt is already installed"));
        }
        rb.raw_set("opt", lua.create_userdata(Node(String::new()))?)?;
        lua.set_app_data(Options::default());
    } else {
        let value = rb.raw_get::<mlua::AnyUserData>("opt")?;
        if !value.is::<Node>() || !value.borrow::<Node>()?.0.is_empty() {
            return Err(error("rb.opt was replaced"));
        }
    }
    let options = lua.app_data_ref::<Options>().expect("options installed");
    if options.0.keys().any(|p| {
        p == path || p.starts_with(&format!("{path}.")) || path.starts_with(&format!("{p}."))
    }) {
        return Err(error(format!("duplicate or overlapping option {path:?}")));
    }
    drop(options);
    let handler = Handler {
        get: lua.create_function(move |lua, ()| get(lua))?,
        patch: lua.create_function(move |lua, table| patch(lua, table))?,
    };
    lua.app_data_mut::<Options>()
        .expect("options installed")
        .0
        .insert(path.into(), handler);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn object(lua: &Lua, enabled: bool) -> mlua::Result<Table> {
        let table = lua.create_table()?;
        table.set("enabled", enabled)?;
        Ok(table)
    }

    #[test]
    fn deeply_nested_patches_fail_before_the_handler_runs() -> mlua::Result<()> {
        let lua = Lua::new();
        register(
            &lua,
            "permissions",
            |lua| object(lua, true),
            |_, _| panic!("invalid nesting must not reach the patch handler"),
        )?;
        let result = lua
            .load("local t = {}; for i = 1, 10000 do t = {nested = t} end; rb.opt.permissions = t")
            .exec();
        assert!(result.unwrap_err().to_string().contains("nesting"));
        Ok(())
    }

    #[test]
    fn namespaces_and_nested_objects_validate_atomically() -> mlua::Result<()> {
        let lua = Lua::new();
        register(&lua, "permissions", |lua| object(lua, true), |_, _| Ok(()))?;
        register(&lua, "selfdev", |lua| object(lua, true), |_, _| Ok(()))?;
        let state = Arc::new(Mutex::new(false));
        let read = state.clone();
        let write = state.clone();
        register(
            &lua,
            "ui.inspect",
            move |lua| object(lua, *read.lock().unwrap()),
            move |_, patch| {
                assert!(patch.metatable().is_none());
                // Validate everything before mutating the host's state.
                for key in patch.clone().pairs::<String, Value>() {
                    if key?.0 != "enabled" {
                        return Err(error("unknown inspect setting"));
                    }
                }
                let Value::Boolean(enabled) = patch.raw_get::<Value>("enabled")? else {
                    return Err(error("enabled must be boolean"));
                };
                *write.lock().unwrap() = enabled;
                Ok(())
            },
        )?;
        lua.load(
            r#"
            assert(rb.opt.permissions.enabled)
            assert(rb.opt.selfdev.enabled)
            assert(not rb.opt.ui.inspect.enabled)
            rb.opt.ui.inspect = { enabled = true }
            assert(rb.opt.ui.inspect.enabled)
            local snapshot = rb.opt.ui.inspect
            snapshot.enabled = false
            assert(rb.opt.ui.inspect.enabled)
            rb.opt.ui.inspect = snapshot
            assert(not rb.opt.ui.inspect.enabled)
            for _, patch in ipairs({{enabled=true, typo=1}, {enabled=1}, {typo=true}}) do
                assert(not pcall(function() rb.opt.ui.inspect = patch end))
                assert(not rb.opt.ui.inspect.enabled)
            end
            assert(not pcall(function() rb.opt.ui.inspect = false end))
            assert(not pcall(function() return rb.opt.unknown end))
            assert(not pcall(function() rb.opt.unknown = {} end))
            assert(not pcall(function() return rb.opt.ui.unknown end))
            assert(not pcall(function() rb.opt.ui.unknown = {} end))
            assert(not pcall(function() rb.opt.ui = {} end))
            assert(not pcall(function() rb.opt.register = function() end end))
            assert(not pcall(function() setmetatable(rb.opt, {}) end))
            assert(not pcall(function() setmetatable(rb.opt.ui, {}) end))
            assert(not pcall(function() getmetatable(rb.opt).__index = function() end end))
            assert(not pcall(function() rawset(rb.opt, 'permissions', {}) end))
            assert(rb.opt.permissions.enabled)
        "#,
        )
        .exec()?;
        assert!(!*state.lock().unwrap());
        assert!(register(&lua, "ui", |lua| object(lua, true), |_, _| Ok(())).is_err());
        assert!(register(&lua, "permissions", |lua| object(lua, true), |_, _| Ok(())).is_err());
        assert!(register(&lua, "ui..bad", |lua| object(lua, true), |_, _| Ok(())).is_err());
        Ok(())
    }

    #[test]
    fn snapshots_copy_nested_data_and_strip_methods() -> mlua::Result<()> {
        let lua = Lua::new();
        let retained = lua.create_table()?;
        let nested = object(&lua, true)?;
        retained.set("nested", nested)?;
        let meta = lua.create_table()?;
        meta.set("__index", lua.create_function(|_, ()| Ok(true))?)?;
        retained.set_metatable(Some(meta))?;
        register(&lua, "test", move |_| Ok(retained.clone()), |_, _| Ok(()))?;
        lua.load(
            r#"
            local a = rb.opt.test
            a.nested.enabled = false
            assert(rb.opt.test.nested.enabled)
            assert(getmetatable(a) == nil)
            assert(a.method == nil)
        "#,
        )
        .exec()
    }

    #[test]
    fn snapshots_preserve_null_and_empty_arrays() -> mlua::Result<()> {
        let lua = Lua::new();
        let expected = serde_json::json!({"optional":null,"list":[]});
        let Value::Table(input) = crate::json::to_lua(&lua, &expected)? else {
            unreachable!()
        };
        let copied = snapshot(&lua, input)?;
        assert_eq!(crate::json::from_lua(&Value::Table(copied))?, expected);
        Ok(())
    }

    #[test]
    fn registration_does_not_overwrite_foreign_options() -> mlua::Result<()> {
        let lua = Lua::new();
        let options = lua.create_table()?;
        let meta = lua.create_table()?;
        options.set_metatable(Some(meta.clone()))?;
        crate::rb_table(&lua)?.set("opt", options.clone())?;
        assert!(register(&lua, "test", |lua| object(lua, true), |_, _| Ok(())).is_err());
        assert_eq!(options.metatable(), Some(meta));
        Ok(())
    }
}
