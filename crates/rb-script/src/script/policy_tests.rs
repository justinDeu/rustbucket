//! The shipped permission policy: the modes, the rules and the read-only
//! shell catalog that the `permissions` plugin registers, and how a user
//! `init.lua` changes them. The engine's own mechanics are tested in
//! `permissions/engine.rs` against a registry built in Rust.

use crate::script::test_support::bundled_engine;
use crate::testing::scratch_dir;
use rb_schema::tool::ToolDescriptor;
use rb_tools::Tool;
use rb_tools::permissions::PermissionEffect;
use rb_tools::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
use rb_tools::permissions::tool_name::ToolName;
use std::path::PathBuf;

fn shell_request(mode: &str) -> PermissionRequest {
    PermissionRequest {
        session_id: "s1".to_string(),
        mode: mode.to_string(),
        tool: ToolName::Shell,
        category: PermissionCategory::Execute,
        cwd: CwdFacts {
            raw: PathBuf::from("/tmp/project"),
            canonical: PathBuf::from("/tmp/project"),
            inside_workspace: true,
        },
        command: None,
        resources: Vec::new(),
        tags: vec!["tool.shell".to_string(), "category.execute".to_string()],
        reroot: None,
    }
}

#[test]
fn engine_lists_default_modes() {
    let (_host, engine) = bundled_engine();
    let modes = engine.list_modes().unwrap();
    let names: Vec<&str> = modes.iter().map(|m| m.name.as_str()).collect();
    assert!(names.contains(&"plan"));
    assert!(names.contains(&"regular"));
    assert!(names.contains(&"dangerous"));
    assert!(names.contains(&"auto"));
}

#[test]
fn missing_user_init_is_ok() {
    let (host, _engine) = bundled_engine();
    let path = scratch_dir().join("init.lua");
    host.load_user_init(&path)
        .expect("missing user init must be ok");
}

#[test]
fn user_init_can_patch_default_mode() {
    let (host, engine) = bundled_engine();
    let path = scratch_dir().join("init.lua");
    std::fs::write(
        &path,
        r#"
local allow = rb.permissions.get_mode("dangerous")
allow:deny({
  id = "deny-from-user-init",
  when = { tool = "shell" },
})
"#,
    )
    .expect("write tmp init");
    host.load_user_init(&path).expect("user init should load");
    let _ = std::fs::remove_file(&path);

    let decision = engine
        .evaluate(shell_request("dangerous"), "dangerous")
        .expect("eval");
    assert_eq!(decision.effect, PermissionEffect::Deny);
    assert_eq!(decision.matched_rules, vec!["deny-from-user-init"]);
}

#[test]
fn stdlib_modes_load_and_evaluate() {
    let (_host, engine) = bundled_engine();
    assert!(engine.has_mode("plan"));
    assert!(engine.has_mode("regular"));
    assert!(engine.has_mode("dangerous"));

    let plan = engine
        .evaluate(shell_request("plan"), "plan")
        .expect("plan eval");
    assert_eq!(plan.effect, PermissionEffect::Deny);

    let regular = engine
        .evaluate(shell_request("regular"), "regular")
        .expect("regular eval");
    assert_eq!(regular.effect, PermissionEffect::Ask);

    let allow = engine
        .evaluate(shell_request("dangerous"), "dangerous")
        .expect("allow eval");
    assert_eq!(allow.effect, PermissionEffect::Allow);
}

/// A write into `.git` or `.rustbucket` always asks, unless the mode lets
/// everything through without asking: `dangerous` allows by default, so it
/// runs such a write like any other. `regular` still asks.
#[test]
fn dangerous_writes_into_git_and_rustbucket_run_without_asking() {
    use rb_tools::write_file::WriteFileTool;
    let dir = scratch_dir();
    let cwd = std::fs::canonicalize(&dir).unwrap();
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    std::fs::create_dir_all(cwd.join(".rustbucket")).unwrap();
    let (_host, engine) = bundled_engine();
    let write = |path: &str, mode: &str| {
        let request = rb_tools::permissions::request::build_permission_request(
            "test-session",
            mode,
            WriteFileTool::default().descriptor(),
            &serde_json::json!({ "path": path, "content": "x" }),
            &cwd,
            &rb_tools::scope::ScopeRoots::new(&cwd, &[], None),
        )
        .expect("build_permission_request");
        engine.evaluate(request, mode).expect("eval").effect
    };
    for path in [
        ".git/config",
        ".git/hooks/pre-commit",
        ".rustbucket/init.lua",
    ] {
        assert_eq!(write(path, "dangerous"), PermissionEffect::Allow, "{path}");
        assert_eq!(write(path, "regular"), PermissionEffect::Ask, "{path}");
    }
}

#[test]
fn load_user_init_returns_err_on_syntax_error() {
    let (host, _engine) = bundled_engine();
    let path = scratch_dir().join("init.lua");
    std::fs::write(&path, "this is not valid lua !!!").expect("write");
    let result = host.load_user_init(&path);
    let _ = std::fs::remove_file(&path);
    assert!(result.is_err());
}

#[test]
fn load_user_init_returns_err_on_runtime_error() {
    let (host, _engine) = bundled_engine();
    let path = scratch_dir().join("init.lua");
    // Calling get_mode with a name that doesn't exist raises a runtime error.
    std::fs::write(&path, r#"rb.permissions.get_mode("nonexistent-mode-xyz")"#).expect("write");
    let result = host.load_user_init(&path);
    let _ = std::fs::remove_file(&path);
    assert!(result.is_err());
}

/// Build a shell PermissionRequest using the real ShellTool descriptor so
/// the command field is populated via analyze_shell_command.
fn shell_cmd_request(cmd: &str, mode: &str) -> PermissionRequest {
    use rb_tools::Tool;
    use rb_tools::permissions::request::build_permission_request;
    use rb_tools::shell::ShellTool;
    use serde_json::json;

    let tool = ShellTool::new();
    let descriptor = tool.descriptor();
    let cwd = std::path::PathBuf::from("/tmp/project");
    let args = json!({ "command": cmd });
    build_permission_request(
        "test-session",
        mode,
        descriptor,
        &args,
        &cwd,
        &rb_tools::scope::ScopeRoots::new(&cwd, &[], None),
    )
    .expect("build_permission_request")
}

// The plan mode verdicts for the read-only shell catalog are in
// `read_only_tests.rs`.

// ── regression: other modes unaffected ──────────────────────────────────

#[test]
fn regular_mode_ls_asks() {
    // Regular mode asks before every shell call. The read-only catalog
    // tags `ls`, but only plan mode lists the rule that reads the tag.
    let (_host, engine) = bundled_engine();
    let req = shell_cmd_request("ls", "regular");
    let decision = engine.evaluate(req, "regular").expect("eval");
    assert_eq!(decision.effect, PermissionEffect::Ask);
    assert_eq!(decision.matched_rules, vec!["rule.ask-shell"]);
}

#[test]
fn regular_mode_unknown_shell_asks_with_reason() {
    let (_host, engine) = bundled_engine();
    let req = shell_cmd_request("cargo build", "regular");
    let decision = engine.evaluate(req, "regular").expect("eval");
    assert_eq!(decision.effect, PermissionEffect::Ask);
    assert_eq!(decision.matched_rules, vec!["rule.ask-shell"]);
    assert_eq!(
        decision.reason.as_deref(),
        Some("shell command requires approval")
    );
}

#[test]
fn regular_mode_does_not_list_the_read_only_shell_rule() {
    // The engine reads the host's registry, so this is the one it judges by.
    let (host, _engine) = bundled_engine();
    let registry = host.registry();
    let registry = registry.lock().unwrap();
    let regular = registry.mode("regular").expect("regular mode");
    assert!(
        !regular
            .rule_ids
            .iter()
            .any(|id| id == "rule.allow-read-only-shell"),
        "regular mode must ask before every shell command"
    );
}

#[test]
fn plan_mode_new_rule_registered() {
    // Sanity: the new rule is registered by the permissions plugin.
    // The engine reads the host's registry, so this is the one it judges by.
    let (host, _engine) = bundled_engine();
    let registry = host.registry();
    let registry = registry.lock().unwrap();
    registry
        .rule("rule.allow-read-only-shell")
        .expect("rule.allow-read-only-shell should be registered");
}

#[test]
fn clear_all_from_user_init_empties_modes() {
    let (host, engine) = bundled_engine();
    let path = scratch_dir().join("init.lua");
    std::fs::write(&path, "rb.permissions.clear_all()").expect("write");
    host.load_user_init(&path).expect("user init loads");
    let _ = std::fs::remove_file(&path);

    let modes = engine.list_modes().expect("list_modes");
    assert!(modes.is_empty());
}

// ── MCP tools ────────────────────────────────────────────────────────────

/// The request a call of an MCP tool makes: tagged with its server and
/// whatever the host vouches for.
fn mcp_request(mode: &str, tags: &[&str]) -> PermissionRequest {
    use rb_schema::tool::{PermissionParamSpec, ToolCategory, ToolDescriptor, ToolPermissionSpec};
    let descriptor = ToolDescriptor {
        name: "mcp__fs__write".to_string(),
        description: "write a file".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
        category: ToolCategory::Execute,
        permission: ToolPermissionSpec {
            category: ToolCategory::Execute,
            params: vec![PermissionParamSpec::Mcp {
                server: "fs".to_string(),
                tool: "write".to_string(),
                tags: tags.iter().map(|t| t.to_string()).collect(),
            }],
        },
        concurrency: Default::default(),
    };
    rb_tools::permissions::request::build_permission_request(
        "s1",
        mode,
        &descriptor,
        &serde_json::json!({}),
        std::path::Path::new("/tmp"),
        &rb_tools::scope::ScopeRoots::new(std::path::Path::new("/tmp"), &[], None),
    )
    .expect("request")
}

#[test]
fn an_mcp_tool_asks_in_regular_mode_and_is_denied_in_plan_mode() {
    let (_host, engine) = bundled_engine();
    let req = mcp_request("regular", &[]);
    assert!(req.tags.contains(&"mcp".to_string()));
    assert!(req.tags.contains(&"mcp.server.fs".to_string()));
    let effect = |mode: &str| {
        engine
            .evaluate(mcp_request(mode, &[]), mode)
            .unwrap()
            .effect
    };
    assert_eq!(effect("regular"), PermissionEffect::Ask);
    assert_eq!(effect("plan"), PermissionEffect::Deny);
    assert_eq!(effect("dangerous"), PermissionEffect::Allow);
}

#[test]
fn a_trusted_read_only_mcp_tool_runs_without_asking() {
    let (_host, engine) = bundled_engine();
    for mode in ["plan", "regular"] {
        let decision = engine
            .evaluate(mcp_request(mode, &["mcp.hint.read_only"]), mode)
            .unwrap();
        assert_eq!(decision.effect, PermissionEffect::Allow, "{mode}");
    }
}

#[test]
fn an_mcp_tool_that_needs_the_user_asks_even_in_dangerous_mode() {
    let (_host, engine) = bundled_engine();
    let decision = engine
        .evaluate(
            mcp_request("dangerous", &["mcp.requires_user"]),
            "dangerous",
        )
        .unwrap();
    assert_eq!(decision.effect, PermissionEffect::Ask);
}

#[test]
fn a_user_deny_rule_on_one_mcp_tool_names_its_reason() {
    let (host, engine) = bundled_engine();
    let path = scratch_dir().join("mcp-init.lua");
    std::fs::write(
        &path,
        r#"
for _, name in ipairs({ "plan", "regular", "dangerous" }) do
  rb.permissions.get_mode(name):deny({
    id = "no-fs-writes",
    when = { tool = "mcp__fs__write" },
    reason = "writes go through edit_file here",
  })
end
"#,
    )
    .unwrap();
    host.load_user_init(&path).expect("init");
    let _ = std::fs::remove_file(&path);
    let decision = engine
        .evaluate(mcp_request("dangerous", &[]), "dangerous")
        .unwrap();
    assert_eq!(decision.effect, PermissionEffect::Deny);
    assert_eq!(
        decision.reason.as_deref(),
        Some("writes go through edit_file here")
    );
}

/// A read-category descriptor, as the engine registers `exit_plan` (a tool
/// of its own that lives above this crate): the gate reads only the
/// descriptor, and the rule matches the tool's name.
fn read_descriptor(name: &str) -> ToolDescriptor {
    ToolDescriptor {
        name: name.to_string(),
        description: String::new(),
        input_schema: serde_json::json!({"type": "object"}),
        category: rb_tools::ToolCategory::Read,
        permission: rb_tools::ToolPermissionSpec {
            category: rb_tools::ToolCategory::Read,
            params: Vec::new(),
        },
        concurrency: rb_tools::Concurrency::Exclusive,
    }
}

/// Auto's tier 0 through the whole gate, on the shipped runtime policy: the
/// rules the mode lists settle benign calls with no ask for a reviewer to
/// answer, while the asks that belong to the owner survive them (protected
/// configuration, and a path outside the workspace). The same behavior the
/// Lua spec of the component pins end to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_tier_zero_allows_benign_calls_and_keeps_the_owners_asks() {
    let (_host, engine) = bundled_engine();
    let cwd = scratch_dir();
    let shell = rb_tools::shell::ShellTool::new();
    let edit = rb_tools::edit_file::EditFileTool::new();
    let exit_plan = read_descriptor("exit_plan");

    async fn decide(
        engine: &rb_tools::permissions::PermissionEngine,
        cwd: &std::path::Path,
        name: &str,
        descriptor: &ToolDescriptor,
        input: &serde_json::Value,
    ) -> rb_tools::GateDecision {
        let scope = rb_tools::scope::ScopeRoots::new(cwd, &[], None);
        rb_tools::ToolGate::check(
            engine,
            &rb_tools::GateCall {
                name,
                descriptor,
                input,
            },
            &rb_tools::GateContext {
                session_id: "s",
                mode: "auto",
                cwd,
                scope: &scope,
            },
        )
        .await
        .expect("a decision")
    }

    // Tier 0: no rule asked, so no reviewer and no card.
    for (name, descriptor, input) in [
        (
            "shell",
            shell.descriptor(),
            serde_json::json!({"command": "ls -la"}),
        ),
        (
            "edit_file",
            edit.descriptor(),
            serde_json::json!({"path": "src/x.rs", "old_string": "a", "new_string": "b"}),
        ),
        (
            "exit_plan",
            &exit_plan,
            serde_json::json!({"plan": "the plan"}),
        ),
    ] {
        assert!(
            matches!(
                decide(&engine, &cwd, name, descriptor, &input).await,
                rb_tools::GateDecision::Allow { .. }
            ),
            "auto should allow {name} without asking"
        );
    }

    // Still the owner's, write rule or not.
    for (path, because) in [
        (
            "package.json",
            "Protected configuration requires explicit approval",
        ),
        (
            ".git/config",
            "Protected configuration requires explicit approval",
        ),
        ("../outside.rs", "outside the workspace"),
    ] {
        let input = serde_json::json!({"path": path, "old_string": "a", "new_string": "b"});
        let decision = decide(&engine, &cwd, "edit_file", edit.descriptor(), &input).await;
        let rb_tools::GateDecision::Ask(ask) = decision else {
            panic!("a write to {path} should ask, got {decision:?}")
        };
        assert!(
            !ask.eligible_for_auto_review(),
            "{path} goes to the owner, not the reviewer"
        );
        assert!(
            ask.reason
                .as_deref()
                .is_some_and(|reason| reason.contains(because)),
            "{path}: {:?}",
            ask.reason
        );
    }
}

/// Auto mode reads anywhere outside the workspace, except what the read
/// deny list or the harness's own directories cover: those the owner
/// answers, never a rule and never the reviewer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_reads_anywhere_except_what_the_deny_list_covers() {
    use rb_tools::scope::{PathAccess, ScopeNeed};

    let (_host, engine) = bundled_engine();
    let cwd = scratch_dir();
    let home = crate::testing::host_home();

    async fn decide(
        engine: &rb_tools::permissions::PermissionEngine,
        cwd: &std::path::Path,
        input: &serde_json::Value,
    ) -> rb_tools::GateDecision {
        let scope = rb_tools::scope::ScopeRoots::new(cwd, &[], None);
        rb_tools::ToolGate::check(
            engine,
            &rb_tools::GateCall {
                name: "read_file",
                descriptor: rb_tools::read_file::ReadFileTool::new().descriptor(),
                input,
            },
            &rb_tools::GateContext {
                session_id: "s",
                mode: "auto",
                cwd,
                scope: &scope,
            },
        )
        .await
        .expect("a decision")
    }

    // A read outside the workspace that no deny glob covers runs with no
    // card, and the directory it opens is settled for the run.
    let cargo = format!("{home}/.cargo/registry/some-crate");
    let decision = decide(&engine, &cwd, &serde_json::json!({ "path": cargo, })).await;
    match decision {
        rb_tools::GateDecision::Allow { settled, .. } => assert!(
            settled
                .iter()
                .any(|need: &ScopeNeed| need.access == PathAccess::Read
                    && need.dir.ends_with(".cargo/registry")),
            "the read settles the directory it opens: {settled:?}"
        ),
        other => panic!("a read of ~/.cargo/registry should be allowed, got {other:?}"),
    }

    // The deny list covers ~/.ssh: the read asks, and only the owner can
    // answer it.
    let decision = decide(
        &engine,
        &cwd,
        &serde_json::json!({ "path": format!("{home}/.ssh/id_ed25519") }),
    )
    .await;
    let rb_tools::GateDecision::Ask(ask) = decision else {
        panic!("a read of ~/.ssh/id_ed25519 should ask, got {decision:?}")
    };
    assert!(
        !ask.eligible_for_auto_review(),
        "a sensitive read goes to the owner, not the reviewer"
    );
    assert!(
        ask.reason
            .as_deref()
            .is_some_and(|reason| reason.contains("outside the workspace")),
        "{:?}",
        ask.reason
    );
}

/// A shell call the catalog proved read-only carries repo programs off to
/// the run, whatever the mode's own setting. The same allow in a mode that
/// already turns them off is unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_shell_allow_carries_repo_programs_off() {
    let (_host, engine) = bundled_engine();
    let cwd = scratch_dir();

    async fn decide(
        engine: &rb_tools::permissions::PermissionEngine,
        cwd: &std::path::Path,
        mode: &str,
        command: &str,
    ) -> rb_tools::GateDecision {
        let scope = rb_tools::scope::ScopeRoots::new(cwd, &[], None);
        rb_tools::ToolGate::check(
            engine,
            &rb_tools::GateCall {
                name: "shell",
                descriptor: rb_tools::shell::ShellTool::new().descriptor(),
                input: &serde_json::json!({ "command": command }),
            },
            &rb_tools::GateContext {
                session_id: "s",
                mode,
                cwd,
                scope: &scope,
            },
        )
        .await
        .expect("a decision")
    }

    for mode in ["auto", "plan"] {
        match decide(&engine, &cwd, mode, "git log -1").await {
            rb_tools::GateDecision::Allow {
                repo_programs_off, ..
            } => assert!(
                repo_programs_off,
                "{mode} runs a proven read-only git call with repo programs off"
            ),
            other => panic!("{mode} should allow git log, got {other:?}"),
        }
    }
    // A `cd` into the workspace keeps the proof: the line is judged where
    // it runs.
    match decide(&engine, &cwd, "auto", "cd . && git log -1").await {
        rb_tools::GateDecision::Allow {
            repo_programs_off, ..
        } => assert!(
            repo_programs_off,
            "a re-rooted read-only line keeps the guard"
        ),
        other => panic!("auto should allow a re-rooted git log, got {other:?}"),
    }
    // A line that leaves the workspace is not proven read-only, so it asks
    // and gains no guard.
    match decide(&engine, &cwd, "auto", "cd /etc && ls").await {
        rb_tools::GateDecision::Ask { .. } => {}
        other => panic!("a line that leaves the workspace should ask, got {other:?}"),
    }
    // A call that is not a shell call never carries the flag.
    let edit = rb_tools::edit_file::EditFileTool::new();
    let scope = rb_tools::scope::ScopeRoots::new(&cwd, &[], None);
    match rb_tools::ToolGate::check(
        &engine,
        &rb_tools::GateCall {
            name: "edit_file",
            descriptor: edit.descriptor(),
            input: &serde_json::json!({ "path": "src/x.rs", "old_string": "a", "new_string": "b" }),
        },
        &rb_tools::GateContext {
            session_id: "s",
            mode: "auto",
            cwd: &cwd,
            scope: &scope,
        },
    )
    .await
    .expect("a decision")
    {
        rb_tools::GateDecision::Allow {
            repo_programs_off, ..
        } => assert!(!repo_programs_off, "only a shell call carries the guard"),
        other => panic!("auto should allow a workspace write, got {other:?}"),
    }
}
