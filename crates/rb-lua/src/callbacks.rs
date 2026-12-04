//! Lua functions held by Rust under string ids.
//!
//! A registry (a panel, a command, a hook, a statusline segment) is Rust data
//! that names the function to call by id. The table owns the functions in the
//! Lua registry, so the script cannot reach or replace one, and a stored
//! function does not keep the VM alive.

use mlua::{FromLuaMulti, Function, IntoLuaMulti, Lua, RegistryKey};
use std::collections::BTreeMap;
use std::fmt;

/// The id of one registered function.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CallbackId(String);

impl CallbackId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CallbackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for CallbackId {
    fn from(id: &str) -> Self {
        Self(id.to_string())
    }
}

impl From<String> for CallbackId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl AsRef<str> for CallbackId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[derive(Default)]
pub struct CallbackTable {
    callbacks: BTreeMap<CallbackId, RegistryKey>,
}

impl CallbackTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep `function` under `id`. An earlier function under the same id is
    /// replaced.
    pub fn register(
        &mut self,
        lua: &Lua,
        id: impl Into<CallbackId>,
        function: Function,
    ) -> mlua::Result<CallbackId> {
        let id = id.into();
        let key = lua.create_registry_value(function)?;
        self.insert(id.clone(), key);
        Ok(id)
    }

    /// Keep a function the caller already put in the registry.
    pub fn insert(&mut self, id: impl Into<CallbackId>, key: RegistryKey) {
        self.callbacks.insert(id.into(), key);
    }

    pub fn get(&self, id: &str) -> Option<&RegistryKey> {
        self.callbacks.get(&CallbackId::from(id))
    }

    /// The function under `id`, or `None` when it was never registered or has
    /// been removed.
    pub fn function(&self, lua: &Lua, id: &str) -> mlua::Result<Option<Function>> {
        match self.get(id) {
            Some(key) => lua.registry_value(key).map(Some),
            None => Ok(None),
        }
    }

    /// Call the function under `id`.
    pub fn call<A, R>(&self, lua: &Lua, id: &str, args: A) -> mlua::Result<R>
    where
        A: IntoLuaMulti,
        R: FromLuaMulti,
    {
        self.function(lua, id)?
            .ok_or_else(|| mlua::Error::RuntimeError(format!("callback {id:?} is not registered")))?
            .call(args)
    }

    /// Drop the function under `id`. The table forgets it at once. The VM
    /// frees it at its next collection.
    pub fn remove(&mut self, id: &str) -> bool {
        self.callbacks.remove(&CallbackId::from(id)).is_some()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.callbacks.contains_key(&CallbackId::from(id))
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.callbacks.keys().map(CallbackId::as_str)
    }

    pub fn len(&self) -> usize {
        self.callbacks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.callbacks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registered_function_is_called_by_its_id() {
        let lua = Lua::new();
        let mut table = CallbackTable::new();
        let f = lua
            .load("return function(a, b) return a + b end")
            .eval()
            .unwrap();
        let id = table.register(&lua, "add", f).unwrap();
        assert_eq!(id.as_str(), "add");
        assert!(table.contains("add"));
        assert_eq!(table.call::<_, i64>(&lua, "add", (2, 3)).unwrap(), 5);
        assert_eq!(table.ids().collect::<Vec<_>>(), ["add"]);
    }

    #[test]
    fn an_unknown_id_is_none_and_a_call_on_it_an_error() {
        let lua = Lua::new();
        let table = CallbackTable::new();
        assert!(table.function(&lua, "nope").unwrap().is_none());
        let err = table.call::<_, ()>(&lua, "nope", ()).unwrap_err();
        assert!(err.to_string().contains("nope"));
    }

    #[test]
    fn the_same_id_replaces_and_remove_forgets() {
        let lua = Lua::new();
        let mut table = CallbackTable::new();
        let one = lua.load("return function() return 1 end").eval().unwrap();
        let two = lua.load("return function() return 2 end").eval().unwrap();
        table.register(&lua, "f", one).unwrap();
        table.register(&lua, "f", two).unwrap();
        assert_eq!(table.len(), 1);
        assert_eq!(table.call::<_, i64>(&lua, "f", ()).unwrap(), 2);
        assert!(table.remove("f"));
        assert!(!table.remove("f"));
        assert!(table.is_empty());
    }

    #[test]
    fn a_stored_function_does_not_keep_the_vm_alive() {
        let lua = Lua::new();
        let weak = lua.weak();
        let mut table = CallbackTable::new();
        let f = lua.load("return function() end").eval().unwrap();
        table.register(&lua, "f", f).unwrap();
        drop(lua);
        assert!(weak.try_upgrade().is_none());
        drop(table);
    }
}
