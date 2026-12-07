//! The path-scope gate under the stdlib modes: what `regular`, `plan` and
//! `allow` decide about a directory outside the workspace, and how standing
//! allows cover one. The gate's own code is in `rb_tools::permissions::path_scope`.

use crate::script::test_support::bundled_engine;
use rb_tools::Tool;
use rb_tools::edit_file::EditFileTool;
use rb_tools::permissions::engine::AllowSource;
use rb_tools::permissions::path_scope::{ScopeGate, ScopeVerdict};
use rb_tools::permissions::{PermissionEngine, ToolName};
use rb_tools::read_file::ReadFileTool;
use rb_tools::scope::{PathAccess, RootAccess, ScopeRoots, WorkspaceRoot, scope_needs};
use serde_json::json;
use std::path::PathBuf;

struct Fixture {
    _dir: tempfile::TempDir,
    cwd: PathBuf,
    other: PathBuf,
    engine: PermissionEngine,
    read: ReadFileTool,
    edit: EditFileTool,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    let cwd = base.join("work");
    let other = base.join("other");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("f.txt"), "x").unwrap();
    Fixture {
        _dir: dir,
        cwd,
        other,
        engine: bundled_engine().1,
        read: ReadFileTool::new(),
        edit: EditFileTool::new(),
    }
}

fn gate<'a>(f: &'a Fixture, mode: &'a str, scope: &'a ScopeRoots) -> ScopeGate<'a> {
    ScopeGate {
        engine: &f.engine,
        session_id: "s1",
        mode,
        cwd: &f.cwd,
        scope,
    }
}

fn read_verdict(f: &Fixture, mode: &str, roots: &[WorkspaceRoot]) -> ScopeVerdict {
    let scope = ScopeRoots::new(&f.cwd, roots, None);
    gate(f, mode, &scope)
        .check(
            &ToolName::ReadFile,
            f.read.descriptor(),
            &json!({"path": f.other.join("f.txt").to_str().unwrap()}),
        )
        .expect("check")
}

fn edit_verdict(f: &Fixture, mode: &str) -> ScopeVerdict {
    let scope = ScopeRoots::new(&f.cwd, &[], None);
    gate(f, mode, &scope)
        .check(
            &ToolName::EditFile,
            f.edit.descriptor(),
            &json!({
                "path": f.other.join("f.txt").to_str().unwrap(),
                "old_string": "x",
                "new_string": "y",
            }),
        )
        .expect("check")
}

#[test]
fn regular_mode_asks_before_reading_outside_the_workspace() {
    let f = fixture();
    match read_verdict(&f, "regular", &[]) {
        ScopeVerdict::Ask { needs, reason, .. } => {
            assert_eq!(needs.len(), 1);
            assert_eq!(needs[0].dir, f.other);
            assert_eq!(needs[0].access, PathAccess::Read);
            assert!(reason.contains("read"), "{reason}");
            assert!(reason.contains(f.other.to_str().unwrap()), "{reason}");
        }
        other => panic!("expected Ask, got {other:?}"),
    }
}

#[test]
fn a_path_inside_a_root_needs_no_decision() {
    let f = fixture();
    let roots = [WorkspaceRoot {
        path: f.other.to_string_lossy().to_string(),
        access: RootAccess::Read,
    }];
    assert_eq!(
        read_verdict(&f, "regular", &roots),
        ScopeVerdict::Clear { allowed: vec![] }
    );
}

#[test]
fn plan_mode_asks_for_reads_and_refuses_writes() {
    let f = fixture();
    assert!(matches!(
        read_verdict(&f, "plan", &[]),
        ScopeVerdict::Ask { .. }
    ));
    match edit_verdict(&f, "plan") {
        ScopeVerdict::Deny { reason } => {
            assert!(reason.contains("outside the workspace"), "{reason}");
            assert!(reason.contains("/add-dir"), "{reason}");
        }
        other => panic!("expected Deny, got {other:?}"),
    }
}

#[test]
fn dangerous_mode_lets_the_call_through() {
    let f = fixture();
    // The directories the policy allowed come back as settled.
    match read_verdict(&f, "dangerous", &[]) {
        ScopeVerdict::Clear { allowed } => {
            assert_eq!(allowed.len(), 1);
            assert_eq!(allowed[0].dir, f.other);
            assert_eq!(allowed[0].access, PathAccess::Read);
        }
        other => panic!("expected Clear, got {other:?}"),
    }
    match edit_verdict(&f, "dangerous") {
        ScopeVerdict::Clear { allowed } => {
            assert_eq!(allowed.len(), 1);
            assert_eq!(allowed[0].access, PathAccess::Write);
        }
        other => panic!("expected Clear, got {other:?}"),
    }
}

#[test]
fn a_standing_allow_for_the_tool_does_not_open_a_directory() {
    let f = fixture();
    // "Always allow edit_file" is a tool rule. It must not cover a path
    // outside the workspace.
    let rule = PermissionEngine::synthesize_allow_rule(
        &ToolName::EditFile,
        &json!({}),
        std::path::Path::new("/work"),
        AllowSource::Session,
        rb_schema::approval::GrantBreadth::Exact,
    );
    f.engine.add_session_rule(rule);
    assert!(matches!(
        edit_verdict(&f, "regular"),
        ScopeVerdict::Ask { .. }
    ));
}

#[test]
fn a_standing_directory_allow_covers_that_directory_and_access() {
    let f = fixture();
    let scope = ScopeRoots::new(&f.cwd, &[], None);
    let needs = scope_needs(
        f.read.descriptor(),
        &json!({"path": f.other.join("f.txt").to_str().unwrap()}),
        &f.cwd,
        &scope,
    );
    f.engine
        .add_session_rule(PermissionEngine::synthesize_scope_allow(
            &needs[0],
            AllowSource::Project,
        ));
    // The read rule clears reads there, and only reads.
    assert!(matches!(
        read_verdict(&f, "regular", &[]),
        ScopeVerdict::Clear { allowed } if allowed.len() == 1
    ));
    assert!(matches!(
        edit_verdict(&f, "regular"),
        ScopeVerdict::Ask { .. }
    ));
}

#[test]
fn a_write_allow_covers_reads_in_the_same_directory() {
    let f = fixture();
    let scope = ScopeRoots::new(&f.cwd, &[], None);
    let needs = scope_needs(
        f.edit.descriptor(),
        &json!({"path": f.other.join("f.txt").to_str().unwrap()}),
        &f.cwd,
        &scope,
    );
    f.engine
        .add_session_rule(PermissionEngine::synthesize_scope_allow(
            &needs[0],
            AllowSource::Project,
        ));
    assert!(matches!(
        edit_verdict(&f, "regular"),
        ScopeVerdict::Clear { .. }
    ));
    assert!(matches!(
        read_verdict(&f, "regular", &[]),
        ScopeVerdict::Clear { .. }
    ));
}

#[test]
fn a_standing_allow_does_not_cover_a_sibling_directory() {
    let f = fixture();
    let sibling = f.other.parent().unwrap().join("sibling");
    std::fs::create_dir(&sibling).unwrap();
    std::fs::write(sibling.join("f.txt"), "x").unwrap();
    let scope = ScopeRoots::new(&f.cwd, &[], None);
    let needs = scope_needs(
        f.read.descriptor(),
        &json!({"path": f.other.join("f.txt").to_str().unwrap()}),
        &f.cwd,
        &scope,
    );
    f.engine
        .add_session_rule(PermissionEngine::synthesize_scope_allow(
            &needs[0],
            AllowSource::Session,
        ));
    let verdict = gate(&f, "regular", &scope)
        .check(
            &ToolName::ReadFile,
            f.read.descriptor(),
            &json!({"path": sibling.join("f.txt").to_str().unwrap()}),
        )
        .expect("check");
    assert!(matches!(verdict, ScopeVerdict::Ask { .. }));
}
