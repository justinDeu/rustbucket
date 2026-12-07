//! Namespaces another VM owns (overhaul decision 2). One `init.lua` runs in
//! every VM, so `rb.ui.keymap.set` must not fail in the session VM and
//! `rb.permissions.get_mode("dangerous"):deny(...)` must not fail in the
//! daemon's. A namespace of another VM is present and does nothing: any path
//! under it is callable and assignable, the arguments must be plain values
//! or functions, the functions are dropped, and the call is recorded with
//! its owner for `/config`. A call answers with another such value, so a chain of calls
//! and reads goes on; it is empty to `#` and to `pairs`.

use crate::attribution;
use crate::shared::lock;
use mlua::{Lua, MetaMethod, MultiValue, UserData, UserDataMethods, Value};
use std::sync::{Arc, Mutex};

/// A call a namespace of another VM took.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InertCall {
    /// `rb.ui.keymap.set`.
    pub path: String,
    /// The VM that owns the namespace: `ui`, `session` or `daemon`.
    pub vm: String,
    /// `Owner::key` of the caller.
    pub owner: String,
    /// The file the host was running.
    pub source: String,
}

/// The calls of one VM, oldest first.
#[derive(Clone, Default)]
pub struct InertCalls(Arc<Mutex<Vec<InertCall>>>);

impl InertCalls {
    pub fn of(lua: &Lua) -> Self {
        if let Some(calls) = lua.app_data_ref::<InertCalls>() {
            return calls.clone();
        }
        let calls = InertCalls::default();
        lua.set_app_data(calls.clone());
        calls
    }

    pub fn list(&self) -> Vec<InertCall> {
        lock(&self.0).clone()
    }
}

/// The most calls a VM keeps: a loop at load must not grow the list without
/// end.
const MAX_CALLS: usize = 1000;

#[derive(Clone)]
struct Node {
    path: String,
    vm: &'static str,
}

impl UserData for Node {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, node, key: Value| {
            let Value::String(key) = key else {
                return Ok(Value::Nil);
            };
            lua.create_userdata(Node {
                path: format!("{}.{}", node.path, key.to_str()?),
                vm: node.vm,
            })
            .map(Value::UserData)
        });
        // An assignment is dropped like a call: a file that sets a field of
        // what another VM owns goes on.
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |lua, node, (key, value): (Value, Value)| {
                check(&value, &node.path, 1, 0)?;
                let key = match &key {
                    Value::String(key) => key.to_string_lossy().to_string(),
                    _ => "?".to_string(),
                };
                let calls = InertCalls::of(lua);
                let mut list = lock(&calls.0);
                if list.len() < MAX_CALLS {
                    list.push(InertCall {
                        path: format!("{}.{key} =", node.path),
                        vm: node.vm.to_string(),
                        owner: attribution::effective(lua).owner.key(),
                        source: attribution::current_root(lua).label,
                    });
                }
                Ok(())
            },
        );
        methods.add_meta_method(MetaMethod::Call, |lua, node, args: MultiValue| {
            for (index, arg) in args.iter().enumerate() {
                // `self` of a method call is the node itself.
                if let Value::UserData(data) = arg
                    && data.is::<Node>()
                {
                    continue;
                }
                check(arg, &node.path, index + 1, 0)?;
            }
            let calls = InertCalls::of(lua);
            let mut list = lock(&calls.0);
            if list.len() < MAX_CALLS {
                list.push(InertCall {
                    path: node.path.clone(),
                    vm: node.vm.to_string(),
                    owner: attribution::effective(lua).owner.key(),
                    source: attribution::current_root(lua).label,
                });
            }
            drop(list);
            lua.create_userdata(Node {
                path: format!("{}()", node.path),
                vm: node.vm,
            })
            .map(Value::UserData)
        });
        methods.add_meta_method(MetaMethod::Len, |_, _, ()| Ok(0));
        methods.add_meta_method(MetaMethod::Pairs, |lua, _, ()| {
            let next = lua.create_function(|_, _: MultiValue| Ok(Value::Nil))?;
            Ok((next, Value::Nil, Value::Nil))
        });
        methods.add_meta_method(MetaMethod::ToString, |_, node, ()| {
            Ok(format!("{} (the {} VM's)", node.path, node.vm))
        });
    }
}

/// A value an inert call takes: what one VM could hand another, plus the
/// functions it drops.
fn check(value: &Value, path: &str, index: usize, depth: usize) -> mlua::Result<()> {
    match value {
        // What another inert call answered.
        Value::UserData(data) if data.is::<Node>() => Ok(()),
        Value::Nil
        | Value::Boolean(_)
        | Value::Integer(_)
        | Value::Number(_)
        | Value::String(_)
        | Value::Function(_)
        | Value::LightUserData(_) => Ok(()),
        Value::Table(table) if depth < 16 => {
            for pair in table.pairs::<Value, Value>() {
                let (key, value) = pair?;
                check(&key, path, index, depth + 1)?;
                check(&value, path, index, depth + 1)?;
            }
            Ok(())
        }
        Value::Table(_) => Ok(()),
        other => Err(mlua::Error::RuntimeError(format!(
            "{path}: argument {index} is a {}; it takes data and functions",
            other.type_name()
        ))),
    }
}

/// Whether `data` is a namespace of another VM.
pub(crate) fn is_inert(data: &mlua::AnyUserData) -> bool {
    data.is::<Node>()
}

/// Make `rb.<name>` a namespace of the `vm` VM. A namespace this VM has is
/// left alone.
pub fn install(lua: &Lua, name: &str, vm: &'static str) -> mlua::Result<()> {
    let rb = crate::rb_table(lua)?;
    if !matches!(rb.raw_get::<Value>(name)?, Value::Nil) {
        return Ok(());
    }
    replace(lua, name, vm)
}

/// Make `rb.<name>` a namespace of the `vm` VM in place of what this VM has
/// there: a host whose own copy of the namespace must not take calls.
pub fn replace(lua: &Lua, name: &str, vm: &'static str) -> mlua::Result<()> {
    crate::rb_table(lua)?.raw_set(
        name,
        lua.create_userdata(Node {
            path: format!("rb.{name}"),
            vm,
        })?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attribution::{Owner, Root};

    #[test]
    fn any_path_takes_a_call_drops_functions_and_records_it() {
        let vm = crate::Vm::new(crate::VmOptions::default()).unwrap();
        crate::base::install(vm.lua()).unwrap();
        install(vm.lua(), "ui", "ui").unwrap();
        vm.with_root(Root::new(Owner::User, "init.lua"), || {
            vm.run_chunk(
                "init.lua",
                r#"local seen = false
                   rb.ui.keymap.set("insert", "<C-x>", function() seen = true end, { desc = "x" })
                   rb.ui.statusline:insert("left", "clock")
                   local rules = rb.ui.layout.get("x"):clone().rules
                   assert(#rules == 0)
                   for _ in pairs(rules) do error("empty") end
                   for _ in ipairs(rules) do error("empty") end
                   assert(not seen)
                   assert(not pcall(function() rb.ui.keymap.set(coroutine.create(function() end)) end))
                   rb.ui.theme.active = "dark""#,
                std::time::Duration::from_secs(5),
            )
        })
        .unwrap();
        let calls = InertCalls::of(vm.lua()).list();
        let paths: Vec<&str> = calls.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "rb.ui.keymap.set",
                "rb.ui.statusline.insert",
                "rb.ui.layout.get",
                "rb.ui.layout.get().clone",
                "rb.ui.theme.active ="
            ]
        );
        assert_eq!(calls[0].owner, "user");
        assert_eq!(calls[0].vm, "ui");
        assert_eq!(calls[0].source, "init.lua");
    }

    #[test]
    fn a_namespace_the_vm_has_stays() {
        let lua = Lua::new();
        let rb = crate::rb_table(&lua).unwrap();
        rb.set("ui", lua.create_table().unwrap()).unwrap();
        install(&lua, "ui", "ui").unwrap();
        assert!(rb.get::<mlua::Table>("ui").is_ok());
    }
}
