//! The environment rules of plugins 2.5, 6.3 and 6.5.

use crate::{BUDGET, Rig};
use rb_lua::attribution::{Owner, Root};
use rb_lua::mlua::{Function, Value};
use rb_lua::{ModuleRoot, PluginRoot, runtime_path};
use std::path::Path;
use std::time::Duration;

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn message(error: rb_lua::mlua::Error) -> String {
    error.to_string()
}

#[test]
fn require_of_a_standard_library_name_fails_in_a_plugin_environment() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    for name in [
        "_G",
        "io",
        "os",
        "debug",
        "package",
        "coroutine",
        "string",
        "table",
        "math",
        "utf8",
    ] {
        let source = format!("local ok, e = pcall(require, {name:?}) return ok, tostring(e)");
        let (ok, e): (bool, String) = rig.eval(&plugin, &source).unwrap();
        assert!(!ok, "{name}");
        assert_eq!(e, format!("require: {name} is not a module here"));
    }
}

#[test]
fn the_user_environment_may_require_the_standard_library() {
    let rig = Rig::new();
    let user = rig.user();
    let ok: bool = rig
        .eval(
            &user,
            "return require('string') == string and require('io') == io",
        )
        .unwrap();
    assert!(ok);
}

#[test]
fn the_string_metatable_is_locked_in_every_environment() {
    let rig = Rig::new();
    for env in [rig.plugin("p"), rig.user(), rig.project()] {
        let locked: bool = rig.eval(&env, "return getmetatable('') == false").unwrap();
        assert!(locked, "{:?}", env.owner());
    }
    // And in the VM's own globals.
    let locked: bool = rig
        .vm
        .load("return getmetatable('') == false")
        .eval()
        .unwrap();
    assert!(locked);
}

#[test]
fn string_methods_work_and_the_methods_table_cannot_be_changed() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let upper: String = rig
        .eval(&plugin, "return ('abc'):upper() .. ('x'):rep(2)")
        .unwrap();
    assert_eq!(upper, "ABCxx");
    // Replacing a function in the plugin's own copy changes nothing for
    // strings or for other plugins.
    rig.run(&plugin, "string.upper = function() return 'hijacked' end")
        .unwrap();
    let other = rig.plugin("q");
    let still: String = rig
        .eval(&other, "return ('abc'):upper() .. string.upper('x')")
        .unwrap();
    assert_eq!(still, "ABCX");
    let own: String = rig.eval(&plugin, "return ('abc'):upper()").unwrap();
    assert_eq!(own, "ABC", "a string method does not read a plugin's copy");
}

#[test]
fn no_environment_has_a_global_rb_and_the_vm_has_none_either() {
    let rig = Rig::new();
    for env in [rig.plugin("p"), rig.user(), rig.project()] {
        let nil: bool = rig
            .eval(&env, "return _G.rb == nil and rawget(_G, 'rb') == nil")
            .unwrap();
        assert!(nil, "_G.rb in {:?}", env.owner());
        let has_view: bool = rig.eval(&env, "return type(rb) == 'table'").unwrap();
        assert!(has_view, "rb in {:?}", env.owner());
        let listed: bool = rig
            .eval(
                &env,
                "for k in pairs(_G) do if k == 'rb' then return true end end return false",
            )
            .unwrap();
        assert!(!listed, "pairs(_G) lists rb in {:?}", env.owner());
    }
    let none: bool = rig.vm.load("return rb == nil").eval().unwrap();
    assert!(none, "the VM's global table holds no rb");
}

#[test]
fn rb_is_the_environments_own_view_and_cannot_be_assigned_into() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let error = rig.run(&plugin, "rb.log = nil").unwrap_err();
    assert!(message(error).contains("rb is read-only"));
    let error = rig.run(&plugin, "rb.log.info = nil").unwrap_err();
    assert!(message(error).contains("rb is read-only"));
    let error = rig.run(&plugin, "_G.rb = {}").unwrap_err();
    assert!(message(error).contains("rb is read-only"));
    let opaque: bool = rig
        .eval(&plugin, "return getmetatable(rb) == false")
        .unwrap();
    assert!(opaque);
    let works: i64 = rig.eval(&plugin, "return rb.api_level").unwrap();
    assert_eq!(works, 1);
    let count: i64 = rig
        .eval(
            &plugin,
            "local n = 0 for _ in pairs(rb) do n = n + 1 end return n",
        )
        .unwrap();
    assert!(count >= 6, "pairs reads through the view: {count}");
}

#[test]
fn a_namespace_the_plugin_did_not_declare_is_hidden() {
    let rig = Rig::new();
    let env = rig
        .vm
        .new_env(rb_lua::EnvSpec::bundled("p").hide(&["rtp", "plugin"]))
        .unwrap();
    let hidden: bool = rig
        .eval(
            &env,
            "return rb.rtp == nil and rb.plugin == nil and rb.json ~= nil",
        )
        .unwrap();
    assert!(hidden);
    let listed: bool = rig
        .eval(
            &env,
            "for k in pairs(rb) do if k == 'rtp' then return true end end return false",
        )
        .unwrap();
    assert!(!listed);
}

#[test]
fn the_reduced_library_has_what_plugins_6_3_lists_and_nothing_else() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    for present in [
        "assert",
        "error",
        "ipairs",
        "next",
        "pairs",
        "pcall",
        "xpcall",
        "print",
        "rawequal",
        "rawget",
        "rawset",
        "rawlen",
        "select",
        "setmetatable",
        "getmetatable",
        "tonumber",
        "tostring",
        "type",
        "string",
        "table",
        "math",
        "utf8",
        "coroutine",
        "load",
        "require",
        "os.time",
        "os.clock",
        "os.date",
        "string.format",
        "table.concat",
        "math.floor",
        "utf8.char",
    ] {
        let source = format!(
            "local v = _ENV for part in ('{present}'):gmatch('[^.]+') do v = v[part] end return v ~= nil"
        );
        let found: bool = rig.eval(&plugin, &source).unwrap();
        assert!(found, "{present} is missing");
    }
    for absent in [
        "io",
        "debug",
        "package",
        "dofile",
        "loadfile",
        "collectgarbage",
        "os.execute",
        "os.getenv",
        "os.remove",
        "os.rename",
        "os.exit",
        "os.tmpname",
        "os.setlocale",
        "string.dump",
        "loadstring",
        "module",
    ] {
        let source = format!(
            "local v = _ENV for part in ('{absent}'):gmatch('[^.]+') do if v == nil then return true end v = v[part] end return v == nil"
        );
        let gone: bool = rig.eval(&plugin, &source).unwrap();
        assert!(gone, "{absent} is present");
    }
}

#[test]
fn a_plugins_library_tables_are_its_own_copies() {
    let rig = Rig::new();
    let a = rig.plugin("a");
    let b = rig.plugin("b");
    rig.run(
        &a,
        "table.insert = nil math.floor = function() return 'a' end",
    )
    .unwrap();
    let ok: bool = rig
        .eval(&b, "return table.insert ~= nil and math.floor(1.5) == 1")
        .unwrap();
    assert!(ok);
    let user = rig.user();
    let ok: bool = rig.eval(&user, "return table.insert ~= nil").unwrap();
    assert!(ok);
}

#[test]
fn the_user_environment_keeps_the_full_standard_library() {
    let rig = Rig::new();
    let user = rig.user();
    let ok: bool = rig
        .eval(
            &user,
            "return io ~= nil and os.execute ~= nil and package ~= nil and collectgarbage ~= nil and string.dump ~= nil",
        )
        .unwrap();
    assert!(ok);
    let own: bool = rig
        .eval(&user, "x = 1 return _G.x == 1 and rawget(_ENV, 'x') == 1")
        .unwrap();
    assert!(own, "globals the user sets live in the environment");
    let vm_clean: bool = rig.vm.load("return x == nil").eval().unwrap();
    assert!(vm_clean, "and not in the VM's table");
}

#[test]
fn a_loaded_chunk_carries_the_host_prefix_and_the_owners_authority() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let error = rig
        .run(&plugin, "load('error(\"boom\")', 'mine')()")
        .unwrap_err();
    assert!(
        message(error).contains("bundled:p/load:mine"),
        "the chunk name carries the prefix"
    );
    // A script cannot name its chunk as another owner's.
    let who: String = rig
        .eval(
            &plugin,
            "return load('return rb.whoami()', '=user:init.lua')()",
        )
        .unwrap();
    assert_eq!(who, "plugin:p");
    let who: String = rig
        .eval(
            &plugin,
            "return load('return rb.whoami()', '@project:init.lua')()",
        )
        .unwrap();
    assert_eq!(who, "plugin:p");
    let source: String = rig
        .eval(
            &plugin,
            "local f = load('return debug == nil and io == nil') return tostring(f())",
        )
        .unwrap();
    assert_eq!(
        source, "true",
        "a loaded chunk runs in the plugin's environment"
    );
    let (f, e): (Value, String) = rig
        .eval(&plugin, "return load('return 1', 'x', 'b')")
        .map(|(f, e): (Value, Option<String>)| (f, e.unwrap_or_default()))
        .unwrap();
    assert!(
        matches!(f, Value::Function(_)),
        "{e}: mode is forced to text, so text loads"
    );
    let (f, e): (Value, String) = rig
        .eval(&plugin, "return load('\\27Lua')")
        .map(|(f, e): (Value, Option<String>)| (f, e.unwrap_or_default()))
        .unwrap();
    assert!(matches!(f, Value::Nil));
    assert!(e.contains("binary chunk"), "{e}");
    let custom: i64 = rig
        .eval(&plugin, "return load('return n', 'c', 't', { n = 7 })()")
        .unwrap();
    assert_eq!(custom, 7, "a passed table is the environment");
}

#[test]
fn a_plugin_function_called_from_the_user_environment_registers_as_the_plugin() {
    let rig = Rig::new();
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        "lua/x/init.lua",
        "local M = {} function M.setup() return rb.register('x.setup') end return M",
    );
    let plugin = rig.plugin("x");
    let user = rig.user();
    runtime_path::set_module_roots(
        &rig.vm,
        vec![ModuleRoot::for_plugin(
            PluginRoot::Dir(tmp.path().into()),
            "installed",
            "x",
        )],
    )
    .unwrap();
    let _ = plugin;
    // The user's init.lua calls require("x").setup{}, the lazy.nvim habit.
    let _window = rig.vm.open_registration(Owner::User);
    let who: String = rig.eval(&user, "return require('x').setup()").unwrap();
    assert_eq!(who, "plugin:x", "never as the user");
}

#[test]
fn a_user_registration_after_the_user_files_finished_is_rejected() {
    let rig = Rig::new();
    let user = rig.user();
    {
        let _window = rig.vm.open_registration(Owner::User);
        let who: String = rig.eval(&user, "return rb.register('during')").unwrap();
        assert_eq!(who, "user");
        rig.run(&user, "captured = rb.register").unwrap();
    }
    let error = rig
        .eval::<String>(&user, "return rb.register('late')")
        .unwrap_err();
    let text = message(error);
    assert!(text.contains("rb") || text.contains("late"), "{text}");
    assert!(
        text.contains("a user registration is accepted only while the user's files load"),
        "{text}"
    );
    // A captured user function, called later by anyone, is rejected too.
    let captured: Function = user.table().get("captured").unwrap();
    let outcome = rig.vm.with_root(Root::new(Owner::User, "later"), || {
        captured.call::<String>("late")
    });
    assert!(outcome.is_err());
    // A runtime call of the user's is not a registration: whoami still works.
    let who: String = rig.eval(&user, "return rb.whoami()").unwrap();
    assert_eq!(who, "user");
}

#[test]
fn a_project_registration_needs_its_own_window() {
    let rig = Rig::new();
    let project = rig.project();
    let _user_window = rig.vm.open_registration(Owner::User);
    assert!(
        rig.eval::<String>(&project, "return rb.register('p')")
            .is_err()
    );
    let _project_window = rig.vm.open_registration(Owner::Project);
    let who: String = rig.eval(&project, "return rb.register('p')").unwrap();
    assert_eq!(who, "project");
}

#[test]
fn a_loop_inside_a_nested_coroutine_hits_the_deadline() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    for source in [
        "coroutine.wrap(function() while true do end end)()",
        "coroutine.wrap(function() coroutine.wrap(function() while true do end end)() end)()",
        "local co = coroutine.create(function() while true do end end) local ok, e = coroutine.resume(co) if not ok then error(e, 0) end",
        // A handler that swallows the deadline error must not keep running.
        "while true do pcall(function() while true do end end) end",
        "while true do xpcall(function() while true do end end, function(e) return e end) end",
        "while true do local co = coroutine.create(function() while true do end end) coroutine.resume(co) end",
    ] {
        let error = rig
            .vm
            .run_chunk_in(&plugin, "loop.lua", source, Duration::from_millis(100))
            .unwrap_err();
        assert!(message(error).contains("budget exceeded"), "{source}");
    }
    // The VM is usable afterwards.
    let ok: i64 = rig.eval(&plugin, "return 1 + 1").unwrap();
    assert_eq!(ok, 2);
}

#[test]
fn a_deadline_inside_the_coroutine_wrappers_leaves_no_root_behind() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let user = rig.user();
    // The deadline hook can raise between the wrapper's push of a thread's
    // root and its pop. The timing decides where, so run each shape often.
    for source in [
        "while true do coroutine.wrap(function() end)() end",
        "local co = coroutine.wrap(function() while true do coroutine.yield() end end) while true do co() end",
        "while true do local co = coroutine.create(function() end) coroutine.resume(co) end",
        "local co = coroutine.create(function() while true do coroutine.yield() end end) while true do coroutine.resume(co) end",
        "while true do pcall(coroutine.wrap(function() end)) end",
    ] {
        for env in [&plugin, &user] {
            for _ in 0..15 {
                let error = rig
                    .vm
                    .run_chunk_in(env, "x.lua", source, Duration::from_millis(2))
                    .unwrap_err();
                assert!(message(error).contains("budget exceeded"), "{source}");
                let root = rb_lua::attribution::current_root(&rig.vm);
                assert_eq!(root.owner, Owner::Host, "{source}: {root:?}");
                let whoami: Function = rig.vm.rb().unwrap().get("whoami").unwrap();
                assert_eq!(whoami.call::<String>(()).unwrap(), "host", "{source}");
            }
        }
    }
}

#[test]
fn an_outer_root_survives_an_inner_root_that_ends_in_a_deadline() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let user = rig.user();
    let who: String = rig
        .vm
        .with_root(Root::new(Owner::User, "outer"), || {
            for _ in 0..15 {
                let _ = rig.vm.run_chunk_in(
                    &plugin,
                    "x.lua",
                    "while true do coroutine.wrap(function() end)() end",
                    Duration::from_millis(2),
                );
                let root = rb_lua::attribution::current_root(&rig.vm);
                assert_eq!(root.owner, Owner::User, "{root:?}");
            }
            rig.eval(&user, "return rb.whoami()")
        })
        .unwrap();
    assert_eq!(who, "user");
}

#[test]
fn the_wrapped_calls_return_exactly_what_the_stock_ones_do() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let counts: Vec<i64> = rig
        .eval(
            &plugin,
            r#"
            local co = coroutine.create(function() end)
            local co2 = coroutine.create(function() coroutine.yield() end)
            return {
              select('#', pcall(function() end)),
              select('#', pcall(function() return nil end)),
              select('#', pcall(function() return 1, 2 end)),
              select('#', pcall(error)),
              select('#', pcall(error, 'x')),
              select('#', xpcall(function() end, print)),
              select('#', xpcall(error, function(e) return e end, 'x')),
              select('#', coroutine.resume(co)),
              select('#', coroutine.resume(co2)),
              select('#', coroutine.resume(co)),
              table.pack(pcall(function() end)).n,
            }
            "#,
        )
        .unwrap();
    // The stock Lua 5.4 counts, for the same calls.
    assert_eq!(counts, vec![1, 2, 3, 2, 2, 1, 2, 1, 1, 2, 1]);
    // The VM's own global `pcall` is the wrapped one too.
    let n: i64 = rig
        .vm
        .load("return select('#', pcall(function() end))")
        .eval()
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn the_user_environment_gets_the_deadline_too() {
    let rig = Rig::new();
    let user = rig.user();
    let error = rig
        .vm
        .run_chunk_in(
            &user,
            "init.lua",
            "while true do end",
            Duration::from_millis(100),
        )
        .unwrap_err();
    assert!(message(error).contains("budget exceeded"));
}

#[test]
fn a_script_yields_through_the_wrapped_pcall_and_coroutine() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let out: String = rig
        .eval(
            &plugin,
            r#"
            local gen = coroutine.wrap(function()
                local ok, v = pcall(function() return coroutine.yield('first') end)
                local ok2, e = pcall(error, 'inner', 0)
                coroutine.yield(tostring(ok) .. tostring(v) .. tostring(ok2) .. e)
                return 'done'
            end)
            local a = gen()
            local b = gen('resumed')
            return a .. '|' .. b .. '|' .. gen()
            "#,
        )
        .unwrap();
    assert_eq!(out, "first|trueresumedfalseinner|done");
    let failing = rig
        .eval::<String>(
            &plugin,
            "return coroutine.wrap(function() error('bad', 0) end)()",
        )
        .unwrap_err();
    assert!(message(failing).contains("bad"));
    let dead = rig
        .eval::<()>(&plugin, "local f = coroutine.wrap(function() end) f() f()")
        .unwrap_err();
    assert!(message(dead).contains("dead coroutine"));
}

#[test]
fn a_coroutine_plugin_code_creates_inherits_the_root_of_its_creator() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let user = rig.user();
    // The user's function reaches `rb.whoami` itself: its caller is the user.
    rig.run(&user, "function whoami_here() return rb.whoami() end")
        .unwrap();
    let user_fn: Function = user.table().get("whoami_here").unwrap();
    rig.run(
        &plugin,
        "function make(f) co = coroutine.create(f) end function go() return coroutine.resume(co) end",
    )
    .unwrap();
    let make: Function = plugin.table().get("make").unwrap();
    let go: Function = plugin.table().get("go").unwrap();
    // The coroutine is made while the root is the plugin's...
    rig.vm
        .with_root(Root::new(Owner::Plugin("p".into()), "hook"), || {
            make.call::<()>(user_fn.clone())
        })
        .unwrap();
    // ...and resumed later under the user's root.
    let (ok, who): (bool, String) = rig
        .vm
        .with_root(Root::new(Owner::User, "init"), || go.call(()))
        .unwrap();
    assert!(ok);
    assert_eq!(
        who, "plugin:p",
        "the coroutine kept the root of the thread that made it"
    );
    // Outside a coroutine, the same function under the user's root is the user's.
    let who: String = rig
        .vm
        .with_root(Root::new(Owner::User, "init"), || user_fn.call(()))
        .unwrap();
    assert_eq!(who, "user");
}

#[test]
fn a_wrapped_coroutine_keeps_its_root_too() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let user = rig.user();
    rig.run(&user, "function whoami_here() return rb.whoami() end")
        .unwrap();
    let user_fn: Function = user.table().get("whoami_here").unwrap();
    rig.run(
        &plugin,
        "function make(f) gen = coroutine.wrap(f) end function go() return gen() end",
    )
    .unwrap();
    let make: Function = plugin.table().get("make").unwrap();
    let go: Function = plugin.table().get("go").unwrap();
    rig.vm
        .with_root(Root::new(Owner::Plugin("p".into()), "hook"), || {
            make.call::<()>(user_fn)
        })
        .unwrap();
    let who: String = rig
        .vm
        .with_root(Root::new(Owner::User, "init"), || go.call(()))
        .unwrap();
    assert_eq!(who, "plugin:p");
}

#[test]
fn attribution_follows_the_table_for_every_root_and_caller() {
    let rig = Rig::new();
    let p = rig.plugin("p");
    let q = rig.plugin("q");
    let user = rig.user();
    let project = rig.project();
    for (env, name) in [(&p, "p"), (&q, "q"), (&user, "u"), (&project, "j")] {
        rig.run(
            env,
            &format!("function who_{name}() return rb.whoami() end"),
        )
        .unwrap();
    }
    let call = |root: Owner, env: &rb_lua::Env, name: &str| -> String {
        let f: Function = env.table().get(format!("who_{name}")).unwrap();
        rig.vm
            .with_root(Root::new(root, "test"), || f.call::<String>(()))
            .unwrap()
    };
    let plugin = |n: &str| Owner::Plugin(n.to_string());
    assert_eq!(call(Owner::User, &user, "u"), "user");
    assert_eq!(call(Owner::Project, &project, "j"), "project");
    assert_eq!(call(Owner::User, &project, "j"), "project");
    assert_eq!(call(Owner::Project, &user, "u"), "project");
    assert_eq!(call(plugin("p"), &user, "u"), "plugin:p");
    assert_eq!(call(Owner::User, &p, "p"), "plugin:p");
    assert_eq!(call(Owner::Host, &q, "q"), "plugin:q");
    assert_eq!(call(plugin("p"), &q, "q"), "plugin:q+plugin:p");
    assert_eq!(call(plugin("p"), &p, "p"), "plugin:p");
}

#[test]
fn a_call_through_pcall_is_attributed_to_the_chunk_not_to_the_wrapper() {
    let rig = Rig::new();
    let p = rig.plugin("p");
    let who: String = rig
        .eval(&p, "local ok, who = pcall(rb.whoami) return who")
        .unwrap();
    assert_eq!(who, "plugin:p");
    let user = rig.user();
    let who: String = rig
        .eval(&user, "local ok, who = pcall(rb.whoami) return who")
        .unwrap();
    assert_eq!(who, "user", "the bootstrap's Lua wrapper is not the caller");
}

#[test]
fn require_finds_plugin_modules_once_per_environment_and_proxies_them_for_others() {
    let rig = Rig::new();
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        "lua/shared/init.lua",
        "loads = (loads or 0) + 1 return { value = 41, nested = { x = 1 }, who = function() return rb.whoami() end }",
    );
    let owner = rig.plugin("a");
    let other = rig.plugin("b");
    runtime_path::set_module_roots(
        &rig.vm,
        vec![ModuleRoot::for_plugin(
            PluginRoot::Dir(tmp.path().into()),
            "bundled",
            "a",
        )],
    )
    .unwrap();
    let own: i64 = rig
        .eval(
            &owner,
            "local m = require('shared') m.value = m.value + 1 return m.value",
        )
        .unwrap();
    assert_eq!(own, 42, "the owner gets the module itself");
    let again: bool = rig
        .eval(
            &owner,
            "return require('shared') == require('shared') and loads == 1",
        )
        .unwrap();
    assert!(again, "a module file runs once per environment");
    let seen: i64 = rig.eval(&other, "return require('shared').value").unwrap();
    assert_eq!(seen, 42, "another plugin reads through the proxy");
    let error = rig.run(&other, "require('shared').value = 0").unwrap_err();
    assert!(message(error).contains("read-only"));
    let error = rig.run(&other, "rawset(require('shared'), 'value', 0)");
    assert!(error.is_ok(), "rawset on the proxy only touches the proxy");
    let still: i64 = rig.eval(&owner, "return require('shared').value").unwrap();
    assert_eq!(still, 42, "the owner's table is untouched");
    let opaque: bool = rig
        .eval(&other, "return getmetatable(require('shared')) == false")
        .unwrap();
    assert!(opaque);
    let nested: bool = rig
        .eval(
            &other,
            "local m = require('shared') m.nested.x = 2 return m.nested.x == 2",
        )
        .unwrap();
    assert!(
        nested,
        "nested tables are shared and writable (plugins 6.6)"
    );
    let who: String = rig.eval(&other, "return require('shared').who()").unwrap();
    assert_eq!(
        who, "plugin:a+plugin:b",
        "a plugin function called under another plugin's root is checked against both"
    );
}

#[test]
fn a_user_module_runs_in_the_environment_of_the_code_that_required_it() {
    let rig = Rig::new();
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        "mymod.lua",
        "return { who = function() return rb.whoami() end, name = (...) }",
    );
    let user = rig.user();
    let plugin = rig.plugin("p");
    runtime_path::set_module_roots(
        &rig.vm,
        vec![ModuleRoot::new(
            PluginRoot::Config(tmp.path().into()),
            "user",
        )],
    )
    .unwrap();
    let name: String = rig.eval(&user, "return require('mymod').name").unwrap();
    assert_eq!(name, "mymod");
    let who: String = rig.eval(&user, "return require('mymod').who()").unwrap();
    assert_eq!(who, "user");
    // The plugin gets its own instance, run in the plugin's environment, so a
    // user module carries no user authority into plugin code.
    let who: String = rig.eval(&plugin, "return require('mymod').who()").unwrap();
    assert_eq!(who, "plugin:p");
    let distinct: bool = rig.eval(&plugin, "return require('mymod') ~= nil").unwrap();
    assert!(distinct);
    let error = rig.run(&plugin, "error('x')").unwrap_err();
    assert!(message(error).contains("bundled:p/"));
}

#[test]
fn module_files_are_named_by_owner_and_a_failure_names_the_file() {
    let rig = Rig::new();
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "lua/boom/init.lua", "error('boom')");
    write(tmp.path(), "lua/loopa/init.lua", "return require('loopb')");
    write(tmp.path(), "lua/loopb/init.lua", "return require('loopa')");
    let plugin = rig.plugin("p");
    runtime_path::set_module_roots(
        &rig.vm,
        vec![ModuleRoot::for_plugin(
            PluginRoot::Dir(tmp.path().into()),
            "bundled",
            "p",
        )],
    )
    .unwrap();
    let error = rig.run(&plugin, "require('boom')").unwrap_err();
    let text = message(error);
    assert!(text.contains("bundled:p/lua/boom/init.lua"), "{text}");
    let error = rig.run(&plugin, "require('loopa')").unwrap_err();
    assert!(message(error).contains("loop or previous error"));
    let error = rig.run(&plugin, "require('missing.mod')").unwrap_err();
    assert!(message(error).contains("not found"));
    let error = rig.run(&plugin, "require('../x')").unwrap_err();
    assert!(message(error).contains("not a valid module name"));
}

#[test]
fn a_module_of_a_plugin_without_an_environment_is_an_error() {
    let rig = Rig::new();
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "lua/ghost/init.lua", "return {}");
    let user = rig.user();
    runtime_path::set_module_roots(
        &rig.vm,
        vec![ModuleRoot::for_plugin(
            PluginRoot::Dir(tmp.path().into()),
            "bundled",
            "nobody",
        )],
    )
    .unwrap();
    let error = rig.run(&user, "require('ghost')").unwrap_err();
    assert!(message(error).contains("has no environment"));
}

#[test]
fn no_package_path_no_c_modules_and_one_searcher() {
    let rig = Rig::new();
    let (path, cpath, loadlib, searchers): (String, String, bool, i64) = rig
        .vm
        .load("return package.path, package.cpath, package.loadlib == nil, #package.searchers")
        .eval()
        .unwrap();
    assert_eq!(path, "");
    assert_eq!(cpath, "");
    assert!(loadlib);
    assert_eq!(searchers, 2, "the preload searcher and the runtime path");
    // `./x.lua` in the working directory is not found.
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "stray.lua", "return 'stray'");
    // Restores the working directory even when the assertion below fails.
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test changes the process working directory"
            )]
            let _ = std::env::set_current_dir(&self.0);
        }
    }
    let _restore = Restore(std::env::current_dir().unwrap());
    #[expect(
        clippy::disallowed_methods,
        reason = "ratchet: a test changes the process working directory"
    )]
    std::env::set_current_dir(tmp.path()).unwrap();
    let found = rig.vm.load("return pcall(require, 'stray')").eval::<bool>();
    assert!(!found.unwrap());
}

#[test]
fn the_stock_require_resolves_roots_and_preloaded_host_modules() {
    let rig = Rig::new();
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "mymod.lua", "return { value = 42 }");
    write(tmp.path(), "pkg/init.lua", "return { from = 'pkg.init' }");
    write(tmp.path(), "pkg/sub.lua", "return { from = 'pkg.sub' }");
    runtime_path::set_runtime_path(&rig.vm, &[PluginRoot::Config(tmp.path().into())]).unwrap();
    rig.vm
        .load_modules(&[("host.mod", "answer = 7", "stdlib/host_mod.lua")], BUDGET)
        .unwrap();
    let ok: bool = rig
        .vm
        .load(
            r#"
            return require("mymod").value == 42
                and require("pkg").from == "pkg.init"
                and require("pkg.sub").from == "pkg.sub"
                and answer == 7
            "#,
        )
        .eval()
        .unwrap();
    assert!(ok);
    // A plugin sees the host module through its own require.
    let plugin = rig.plugin("p");
    let ok: bool = rig
        .eval(&plugin, "return require('host.mod') == true")
        .unwrap();
    assert!(ok);
}

#[test]
fn rb_rtp_lists_and_finds_across_roots() {
    let rig = Rig::new();
    let high = tempfile::tempdir().unwrap();
    let low = tempfile::tempdir().unwrap();
    write(high.path(), "themes/t.lua", "");
    write(low.path(), "themes/t.lua", "");
    write(low.path(), "prompts/p.md", "");
    runtime_path::set_module_roots(
        &rig.vm,
        vec![
            ModuleRoot::new(PluginRoot::Config(high.path().into()), "user"),
            ModuleRoot::for_plugin(PluginRoot::Dir(low.path().into()), "bundled", "p"),
        ],
    )
    .unwrap();
    let plugin = rig.plugin("p");
    let (n, first, plugin_name): (i64, String, String) = rig
        .eval(
            &plugin,
            "local l = rb.rtp.list() return #l, l[1].origin, l[2].plugin",
        )
        .unwrap();
    assert_eq!((n, first.as_str(), plugin_name.as_str()), (2, "user", "p"));
    let found: String = rig
        .eval(&plugin, "return rb.rtp.find('themes/t.lua')")
        .unwrap();
    assert!(found.starts_with(&high.path().display().to_string()));
    let all: i64 = rig
        .eval(&plugin, "return #rb.rtp.find_all('themes/t.lua')")
        .unwrap();
    assert_eq!(all, 2);
    let none: bool = rig
        .eval(&plugin, "return rb.rtp.find('nope.txt') == nil")
        .unwrap();
    assert!(none);
    let escape: i64 = rig
        .eval(&plugin, "return #rb.rtp.find_all('../x')")
        .unwrap();
    assert_eq!(escape, 0);
    let root: String = rig.eval(&plugin, "return rb.plugin.root()").unwrap();
    assert_eq!(root, low.path().display().to_string());
    let name: String = rig.eval(&plugin, "return rb.plugin.name()").unwrap();
    assert_eq!(name, "p");
    let user = rig.user();
    let nil: bool = rig.eval(&user, "return rb.plugin.name() == nil").unwrap();
    assert!(nil);
    assert!(
        rig.eval::<String>(&user, "return rb.plugin.root()")
            .is_err()
    );
}

#[test]
fn rb_json_round_trips_and_marks_arrays() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let text: String = rig
        .eval(
            &plugin,
            "return rb.json.encode({ b = rb.json.null, a = { 1, 2 }, e = {}, l = rb.json.array({}) })",
        )
        .unwrap();
    assert_eq!(text, r#"{"a":[1,2],"b":null,"e":{},"l":[]}"#);
    let ok: bool = rig
        .eval(
            &plugin,
            "local v = rb.json.decode('{\"a\":null,\"b\":[null,1]}') return v.a == rb.json.null and v.b[1] == rb.json.null and #v.b == 2",
        )
        .unwrap();
    assert!(ok);
    let error = rig
        .eval::<String>(&plugin, "return rb.json.decode('{')")
        .unwrap_err();
    assert!(message(error).contains("rb.json.decode"));
    let error = rig
        .eval::<String>(&plugin, "return rb.json.encode({ f = print })")
        .unwrap_err();
    assert!(message(error).contains("rb.json.encode"));
    let pretty: String = rig
        .eval(
            &plugin,
            "return rb.json.encode({ a = 1 }, { pretty = true })",
        )
        .unwrap();
    assert!(pretty.contains('\n'));
}

#[test]
fn print_and_log_work_in_a_plugin_environment() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    rig.run(
        &plugin,
        "print('a', 1, nil) rb.log.info('msg', { k = 1 }) rb.log.error('e')",
    )
    .unwrap();
    let global_print: bool = rig.vm.load("return print ~= nil").eval().unwrap();
    assert!(global_print);
    let error = rig
        .run(&plugin, "rb.log.info('m', { f = print })")
        .unwrap_err();
    assert!(message(error).contains("rb.log.info"));
}

#[test]
fn rb_has_answers_for_the_features_the_vm_names() {
    let rig = Rig::new();
    rig.vm.add_feature("ui");
    let plugin = rig.plugin("p");
    let (ui, mcp): (bool, bool) = rig
        .eval(&plugin, "return rb.has('ui'), rb.has('mcp')")
        .unwrap();
    assert!(ui && !mcp);
}

#[test]
fn every_core_binding_has_a_descriptor() {
    let rig = Rig::new();
    let coverage = rb_lua::doc::check(&rig.vm).unwrap();
    assert!(coverage.is_complete(), "{coverage:?}");
    let names: Vec<String> = rb_lua::doc::collect(&rig.vm)
        .unwrap()
        .into_iter()
        .flat_map(|m| m.functions.into_iter().map(|f| f.path))
        .collect();
    for expected in [
        "rb.json.encode",
        "rb.log.warn",
        "rb.rtp.find_all",
        "rb.plugin.name",
        "rb.has",
    ] {
        assert!(names.iter().any(|n| n == expected), "{expected}");
    }
}

#[test]
fn a_vm_with_environments_does_not_outlive_its_handle() {
    let weak;
    {
        let rig = Rig::new();
        let plugin = rig.plugin("p");
        rig.run(
            &plugin,
            "function keep() return require end co = coroutine.wrap(function() end)",
        )
        .unwrap();
        weak = rig.vm.weak();
    }
    assert!(
        weak.try_upgrade().is_none(),
        "the VM is freed with its handle"
    );
}

#[test]
fn an_error_a_binding_raises_is_a_plain_message_to_the_script() {
    let rig = Rig::new();
    let plugin = rig.plugin("p");
    let out: String = rig
        .eval(
            &plugin,
            r#"
            local ok, e = pcall(rb.json.decode, '{')
            local seen
            xpcall(rb.json.decode, function(err) seen = err end, '{')
            local co = coroutine.create(function() rb.json.decode('{') end)
            local _, from_resume = coroutine.resume(co)
            return type(e) .. ':' .. e:match('^rb%.json%.decode: ') .. '|' .. type(seen) .. '|' .. type(from_resume)
            "#,
        )
        .unwrap();
    assert_eq!(out, "string:rb.json.decode: |string|string");
}
