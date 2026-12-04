//! `rb.<path>` reaches a module as `require` from the same caller would.

use crate::Rig;
use rb_lua::attribution::{Root, effective};
use rb_lua::doc::{FnDoc, bind};
use rb_lua::{ModuleRoot, PluginRoot, Vm, VmOptions, base, runtime_path};
use std::path::Path;

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

const WHO: &str = "return { who = function() return rb.whoami() end, f = function() end }";

/// The user's and the project's module directories, with one module each
/// and an override of a runtime module in the user's.
struct Dirs {
    user: tempfile::TempDir,
    project: tempfile::TempDir,
}

impl Dirs {
    fn new() -> Self {
        let dirs = Self {
            user: tempfile::tempdir().unwrap(),
            project: tempfile::tempdir().unwrap(),
        };
        write(dirs.user.path(), "lua/rb/mine.lua", WHO);
        write(dirs.project.path(), "lua/rb/theirs.lua", WHO);
        write(
            dirs.user.path(),
            "lua/rb/ui/welcome.lua",
            "return { mine = true, f = function() end }",
        );
        write(
            dirs.user.path(),
            "lua/rb/selfish.lua",
            "local M = rb.selfish or {} return M",
        );
        dirs
    }

    fn roots(&self) -> Vec<ModuleRoot> {
        static RUNTIME: &[(&str, &str)] = &[("lua/rb/ui/welcome.lua", "return { runtime = true }")];
        vec![
            ModuleRoot::new(PluginRoot::Config(self.project.path().into()), "project"),
            ModuleRoot::new(PluginRoot::Config(self.user.path().into()), "user"),
            ModuleRoot::new(PluginRoot::embedded(RUNTIME), "runtime"),
        ]
    }
}

fn whoami(vm: &Vm) {
    let rb = vm.rb().expect("rb");
    bind(
        vm,
        &rb,
        FnDoc::sig("rb.whoami", "fun(): string", "the effective owner"),
        |lua, ()| Ok(effective(lua).owner.key()),
    )
    .expect("whoami");
}

/// A VM whose user and project code runs in the globals, as the hosts run
/// init files.
fn global_vm(dirs: &Dirs) -> Vm {
    let vm = Vm::new(VmOptions::default()).expect("vm");
    base::install(&vm).expect("base");
    whoami(&vm);
    runtime_path::set_module_roots(&vm, dirs.roots()).unwrap();
    rb_lua::lazy::install(&vm).unwrap();
    vm
}

fn eval_as<T: rb_lua::mlua::FromLuaMulti>(
    vm: &Vm,
    root: Root,
    source: &str,
) -> rb_lua::mlua::Result<T> {
    vm.with_root(root, || vm.load(source).eval())
}

#[test]
fn rb_and_require_hand_the_globals_one_table() {
    let dirs = Dirs::new();
    let vm = global_vm(&dirs);
    let same: bool = eval_as(
        &vm,
        Root::new(rb_lua::Owner::User, "init"),
        "return rb.ui.welcome.mine == true and rb.ui.welcome == require('rb.ui.welcome') \
         and rb.mine == require('rb.mine')",
    )
    .unwrap();
    assert!(same, "the override, reached both ways, is one table");
}

#[test]
fn rb_and_require_hand_an_environment_one_module() {
    let dirs = Dirs::new();
    let rig = Rig::new();
    runtime_path::set_module_roots(&rig.vm, dirs.roots()).unwrap();
    rb_lua::lazy::install(&rig.vm).unwrap();
    let user = rig.user();
    // The environment's `rb` is a read-only view, so the module's functions
    // say whether the two are one module.
    let same: bool = rig
        .eval(
            &user,
            "return rb.ui.welcome.f == require('rb.ui.welcome').f and rb.mine.f == require('rb.mine').f",
        )
        .unwrap();
    assert!(same);
}

#[test]
fn a_module_reached_through_rb_is_its_owners() {
    let dirs = Dirs::new();
    let vm = global_vm(&dirs);
    // Called later, from the host, what the module defines is still the
    // user's or the project's.
    let (mine, theirs): (String, String) = eval_as(
        &vm,
        Root::host("timer"),
        "return rb.mine.who(), rb.theirs.who()",
    )
    .unwrap();
    assert_eq!(mine, "user");
    assert_eq!(theirs, "project");

    let rig = Rig::new();
    runtime_path::set_module_roots(&rig.vm, dirs.roots()).unwrap();
    rb_lua::lazy::install(&rig.vm).unwrap();
    let user = rig.user();
    let project = rig.project();
    let mine: String = rig.eval(&user, "return rb.mine.who()").unwrap();
    assert_eq!(mine, "user");
    let theirs: String = rig.eval(&project, "return rb.theirs.who()").unwrap();
    assert_eq!(theirs, "project");
}

#[test]
fn a_module_that_reaches_itself_through_rb_is_a_loop_error() {
    let dirs = Dirs::new();
    let vm = global_vm(&dirs);
    let error = eval_as::<rb_lua::mlua::Value>(
        &vm,
        Root::new(rb_lua::Owner::User, "init"),
        "return rb.selfish",
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("loop or previous error loading module 'rb.selfish'"),
        "{error}"
    );

    let rig = Rig::new();
    runtime_path::set_module_roots(&rig.vm, dirs.roots()).unwrap();
    rb_lua::lazy::install(&rig.vm).unwrap();
    let user = rig.user();
    let error = rig
        .run(&user, "local _ = rb.selfish")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("loop or previous error loading module 'rb.selfish'"),
        "{error}"
    );
}
