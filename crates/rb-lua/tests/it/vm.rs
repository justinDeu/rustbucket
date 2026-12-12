//! The VM constructor and the calls the hosts make on it.

use crate::{BUDGET, Rig};
use rb_lua::attribution::{Owner, Root, current_root};
use rb_lua::{Vm, VmOptions};
use std::time::Duration;

#[test]
fn the_default_vm_keeps_the_legacy_global_rb() {
    let vm = Vm::new(VmOptions::default()).unwrap();
    let rb = vm.rb().unwrap();
    rb.set("marker", 1).unwrap();
    let marker: i64 = vm.load("return rb.marker").eval().unwrap();
    assert_eq!(marker, 1);
}

#[test]
fn a_global_rb_the_script_reassigns_does_not_move_the_bindings() {
    let vm = Vm::new(VmOptions::default()).unwrap();
    let rb = vm.rb().unwrap();
    rb.set("marker", 1).unwrap();
    vm.load("rb = nil").exec().unwrap();
    let again: i64 = vm.rb().unwrap().get("marker").unwrap();
    assert_eq!(again, 1);
}

#[test]
fn run_chunk_stops_a_runaway_chunk_and_run_file_names_the_file() {
    let vm = Vm::new(VmOptions::default()).unwrap();
    let error = vm
        .run_chunk("init", "while true do end", Duration::from_millis(50))
        .unwrap_err();
    assert!(error.to_string().contains("script budget exceeded"));
    let tmp = tempfile::tempdir().unwrap();
    // Exercise a path longer than Lua's diagnostic buffer on every host.
    let dir = tmp.path().join("d".repeat(80));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("init.lua");
    std::fs::write(&path, "error('from the file')").unwrap();
    let error = vm.run_file(&path, BUDGET).unwrap_err();
    assert!(
        error.to_string().contains("init.lua:1: from the file"),
        "{error}"
    );
    let error = vm
        .run_file(&tmp.path().join("missing.lua"), BUDGET)
        .unwrap_err();
    assert!(error.to_string().contains("reading"));
}

#[test]
fn the_root_stack_follows_with_root_and_call_as() {
    let vm = Vm::new(VmOptions::default()).unwrap();
    assert_eq!(current_root(&vm).owner, Owner::Host);
    vm.with_root(Root::new(Owner::User, "a"), || {
        assert_eq!(current_root(&vm).owner, Owner::User);
        vm.with_root(Root::new(Owner::Project, "b"), || {
            assert_eq!(current_root(&vm).owner, Owner::Project);
        });
        assert_eq!(current_root(&vm).owner, Owner::User);
    });
    assert_eq!(current_root(&vm).owner, Owner::Host);
    let error = vm
        .call_as(
            Root::new(Owner::User, "hook"),
            Duration::from_millis(50),
            "hook budget exceeded",
            || vm.load("while true do end").exec(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("hook budget exceeded"));
    assert_eq!(current_root(&vm).owner, Owner::Host);
}

#[test]
fn load_modules_runs_in_order_and_names_the_failing_chunk() {
    let vm = Vm::new(VmOptions::default()).unwrap();
    vm.load_modules(
        &[
            ("a", "order = (order or '') .. 'a'", "stdlib/a.lua"),
            ("b", "order = order .. 'b'", "stdlib/b.lua"),
        ],
        BUDGET,
    )
    .unwrap();
    let order: String = vm.load("return order").eval().unwrap();
    assert_eq!(order, "ab");
    let error = vm
        .load_modules(&[("c", "error('c broke')", "stdlib/c.lua")], BUDGET)
        .unwrap_err();
    assert!(error.to_string().starts_with("stdlib/c.lua: "), "{error}");
    assert_eq!(error.chunk, "stdlib/c.lua");
}

#[test]
fn a_registration_window_closes_when_dropped_and_nests() {
    let rig = Rig::new();
    let user = rig.user();
    let outer = rig.vm.open_registration(Owner::User);
    let inner = rig.vm.open_registration(Owner::User);
    drop(inner);
    assert!(rig.eval::<String>(&user, "return rb.register('x')").is_ok());
    drop(outer);
    assert!(
        rig.eval::<String>(&user, "return rb.register('x')")
            .is_err()
    );
}
