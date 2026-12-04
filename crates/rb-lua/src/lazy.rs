//! `rb` loads the runtime's modules on first use, as Neovim's `vim` table
//! loads `vim.lsp`: reaching `rb.ui.welcome` when the `rb.ui` namespace has
//! no field `welcome` is `require("rb.ui.welcome")`. A field the host set
//! wins. A path with modules under it and none of its own (`rb.todo` for
//! `rb/todo/list.lua`) is a namespace of the same kind. A path with no
//! module is nil, with no error.
//!
//! The module comes from the `require` of the code that reached it: the
//! environment's own when that code runs in one, the global one otherwise.
//! So `rb.x.y` is the table `require("x.y")` returns to the same caller, run
//! once, and a module that reaches itself through `rb` before it returns is
//! a loop error, as with `require`.
use crate::runtime_path;
use mlua::{Function, Lua, Table, Value};
use std::collections::HashMap;
use std::sync::Mutex;

/// What each path is on the roots installed now, hits and misses both. A
/// render that reads `rb.ui.x` every frame asks the roots once. The roots
/// changing forgets them.
#[derive(Default)]
struct Known {
    kinds: Mutex<HashMap<String, Option<Found>>>,
    /// The namespace table made for each path that is one, so `rb.todo` is
    /// one table while the roots stay. Not stored in the parent: a root added
    /// later may make the path a module.
    spaces: Mutex<HashMap<String, mlua::RegistryKey>>,
    /// How many times the roots were searched, for tests.
    searches: std::sync::atomic::AtomicUsize,
}

/// Forget what each path was: the roots changed.
pub(crate) fn forget(lua: &Lua) {
    if let Some(known) = lua.app_data_ref::<Known>() {
        known
            .kinds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        known
            .spaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// How many times the roots were searched for a `rb` path in this VM.
pub fn searches(lua: &Lua) -> usize {
    lua.app_data_ref::<Known>()
        .map(|known| known.searches.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(0)
}

/// How deep under `rb` the host's namespaces are made lazy.
const DEPTH: usize = 3;

/// Modules a build leaves out or that moved, with what reaching them says.
pub(crate) fn gone(name: &str) -> Option<String> {
    if name == "ui" {
        return Some("ui: the ui modules moved: require('rb.ui')".to_string());
    }
    if let Some(rest) = name.strip_prefix("ui.") {
        return Some(format!(
            "{name}: the ui modules moved: require('rb.ui.{rest}')"
        ));
    }
    None
}

/// What a path is on the roots installed now.
#[derive(Clone, Copy)]
enum Found {
    Module,
    Space,
}

enum Kind {
    Found(Found),
    Gone(String),
}

fn kind(lua: &Lua, name: &str) -> mlua::Result<Option<Kind>> {
    if let Some(message) = gone(name) {
        return Ok(Some(Kind::Gone(message)));
    }
    if !runtime_path::valid_module_name(name) {
        return Ok(None);
    }
    if lua.app_data_ref::<Known>().is_none() {
        lua.set_app_data(Known::default());
    }
    if let Some(known) = lua.app_data_ref::<Known>()
        && let Some(found) = known
            .kinds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
    {
        return Ok(found.map(Kind::Found));
    }
    let found = find(lua, name)?;
    if let Some(known) = lua.app_data_ref::<Known>() {
        known
            .searches
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        known
            .kinds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), found);
    }
    Ok(found.map(Kind::Found))
}

fn find(lua: &Lua, name: &str) -> mlua::Result<Option<Found>> {
    let roots = runtime_path::module_roots(lua)?;
    if matches!(runtime_path::resolve(&roots, name), Ok(Some(_))) {
        return Ok(Some(Found::Module));
    }
    let dir = format!("lua/{}", name.replace('.', "/"));
    let any = roots.iter().any(|root| match (&root.approved, &root.root) {
        (Some(approved), crate::PluginRoot::Dir(base) | crate::PluginRoot::Config(base)) => {
            let base = base.join(&dir);
            approved.keys().any(|path| path.starts_with(&base))
        }
        (Some(_), _) => false,
        (None, root) => !root.list(&dir).is_empty(),
    });
    Ok(any.then_some(Found::Space))
}

/// The lazy namespace of path `name`: one table until the roots change.
fn space(lua: &Lua, name: &str) -> mlua::Result<Table> {
    if let Some(known) = lua.app_data_ref::<Known>()
        && let Some(key) = known
            .spaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
    {
        return lua.registry_value(key);
    }
    let space = lua.create_table()?;
    space.set_metatable(Some(lazy_meta(lua, name)?))?;
    let key = lua.create_registry_value(space.clone())?;
    if let Some(known) = lua.app_data_ref::<Known>() {
        known
            .spaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), key);
    }
    Ok(space)
}

/// The module `name` as the code that reached it would `require` it.
fn load(lua: &Lua, name: &str) -> mlua::Result<Value> {
    let owner = crate::attribution::caller_owner(lua);
    if let Some(value) = crate::env::require_as(lua, &owner, name)? {
        return Ok(value);
    }
    let require: Function = lua.globals().get("require")?;
    require.call::<Value>(name)
}

/// Make `rb` and the namespaces under it lazy. A table that has a metatable
/// of its own keeps it and is left as it is.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    let rb = crate::rb_table(lua)?;
    attach(lua, &rb, "rb", 0)
}

fn attach(lua: &Lua, table: &Table, path: &str, depth: usize) -> mlua::Result<()> {
    if depth < DEPTH {
        for pair in table.pairs::<Value, Value>() {
            if let (Value::String(key), Value::Table(child)) = pair? {
                let key = key.to_str()?.to_string();
                attach(lua, &child, &format!("{path}.{key}"), depth + 1)?;
            }
        }
    }
    if table.metatable().is_some() {
        return Ok(());
    }
    table.set_metatable(Some(lazy_meta(lua, path)?))?;
    Ok(())
}

fn lazy_meta(lua: &Lua, path: &str) -> mlua::Result<Table> {
    let meta = lua.create_table()?;
    let path = path.to_string();
    let index = lua.create_function(move |lua, (_, key): (Table, Value)| {
        let Value::String(key) = key else {
            return Ok(Value::Nil);
        };
        let key = key.to_str()?.to_string();
        let name = format!("{path}.{key}");
        match kind(lua, &name)? {
            None => Ok(Value::Nil),
            Some(Kind::Gone(message)) => Err(mlua::Error::RuntimeError(message)),
            Some(Kind::Found(Found::Module)) => load(lua, &name),
            Some(Kind::Found(Found::Space)) => space(lua, &name).map(Value::Table),
        }
    })?;
    meta.raw_set("__index", index)?;
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use crate::{ModuleRoot, PluginRoot, Vm, VmOptions};

    fn vm(files: &'static [(&'static str, &'static str)]) -> Vm {
        let vm = Vm::new(VmOptions::default()).unwrap();
        crate::base::install(vm.lua()).unwrap();
        crate::runtime_path::set_module_roots(
            vm.lua(),
            vec![ModuleRoot::new(
                PluginRoot::embedded_under(files, ""),
                "bundled",
            )],
        )
        .unwrap();
        super::install(vm.lua()).unwrap();
        vm
    }

    #[test]
    fn a_missing_field_is_the_module_of_its_path_and_a_field_wins() {
        static FILES: &[(&str, &str)] = &[
            ("lua/rb/json/extra.lua", "return { extra = true }"),
            ("lua/rb/todo/list.lua", "return { list = true }"),
            ("lua/rb/selfdev.lua", "return { dev = true }"),
            ("lua/rb/api_level.lua", "return { shadowed = true }"),
        ];
        let vm = vm(FILES);
        let lua = vm.lua();
        let check = |code: &str| -> bool { lua.load(code).eval().unwrap() };
        assert!(
            check("return rb.json.extra.extra == true"),
            "under a namespace"
        );
        assert!(check("return rb.json.extra == require('rb.json.extra')"));
        assert!(
            check("return rb.todo.list.list == true"),
            "a module directory"
        );
        assert!(
            check("return rb.todo == rb.todo"),
            "one table per directory"
        );
        assert!(
            check("return type(rb.api_level) == 'number'"),
            "the field wins"
        );
        assert!(check("return rb.json.nothing == nil"), "nil, no error");
        assert!(check("return rb.nothing == nil"));
        assert!(check("return rb.selfdev.dev == true"));
    }

    #[test]
    fn a_path_is_searched_for_once_until_the_roots_change() {
        static FILES: &[(&str, &str)] = &[("lua/rb/todo/list.lua", "return { list = true }")];
        let vm = vm(FILES);
        let lua = vm.lua();
        let read = |code: &str| lua.load(code).exec().unwrap();
        read("local _ = rb.todo.list, rb.todo.nothing");
        let after_first = super::searches(lua);
        assert!(after_first > 0);
        read("local _ = rb.todo.list, rb.todo.nothing");
        assert_eq!(
            super::searches(lua),
            after_first,
            "a hit and a miss are both remembered"
        );
        crate::runtime_path::set_module_roots(
            lua,
            vec![ModuleRoot::new(
                PluginRoot::embedded_under(FILES, ""),
                "bundled",
            )],
        )
        .unwrap();
        read("local _ = rb.todo.list");
        assert!(
            super::searches(lua) > after_first,
            "new roots forget what each path was"
        );
    }

    #[test]
    fn a_root_added_later_makes_a_namespace_or_a_miss_its_module() {
        static OLD: &[(&str, &str)] = &[("lua/rb/x/y.lua", "return { y = true }")];
        static NEW: &[(&str, &str)] = &[
            ("lua/rb/x.lua", "return { x = true }"),
            ("lua/rb/z.lua", "return { z = true }"),
        ];
        let vm = vm(OLD);
        let lua = vm.lua();
        let check = |code: &str| -> bool { lua.load(code).eval().unwrap() };
        assert!(check("return rb.x.y.y == true and rb.x == rb.x"));
        assert!(check("return rb.z == nil"));
        crate::runtime_path::set_module_roots(
            lua,
            vec![
                ModuleRoot::new(PluginRoot::embedded_under(NEW, ""), "bundled"),
                ModuleRoot::new(PluginRoot::embedded_under(OLD, ""), "bundled"),
            ],
        )
        .unwrap();
        assert!(check("return rb.x.x == true"), "the namespace gave way");
        assert!(check("return rb.z.z == true"), "the miss was forgotten");
    }

    #[test]
    fn a_ui_module_by_its_old_name_names_the_new_one() {
        static FILES: &[(&str, &str)] = &[("lua/rb/ui/welcome.lua", "return {}")];
        let vm = vm(FILES);
        let error = vm
            .lua()
            .load("return require('ui.welcome')")
            .eval::<mlua::Value>()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("the ui modules moved: require('rb.ui.welcome')"),
            "{error}"
        );
    }

    #[test]
    fn rb_has_selfdev_is_true_in_every_build() {
        static FILES: &[(&str, &str)] = &[];
        let vm = vm(FILES);
        let has: bool = vm.lua().load("return rb.has('selfdev')").eval().unwrap();
        assert!(has);
    }
}
