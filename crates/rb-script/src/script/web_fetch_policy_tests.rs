//! What the shipped modes decide about `web_fetch`: `regular` asks, `plan`
//! denies, `allow` lets it through, and a user's domain rules open a host
//! without opening the rest. The matcher and the standing allows are tested
//! in `rb_tools::permissions`.

use crate::script::test_support::bundled_engine;
use crate::testing::scratch_dir;
use rb_tools::Tool;
use rb_tools::permissions::engine::AllowSource;
use rb_tools::permissions::request::build_permission_request;
use rb_tools::permissions::{PermissionDecision, PermissionEffect, PermissionEngine, ToolName};
use rb_tools::web_fetch::WebFetchTool;
use serde_json::json;
use std::path::Path;

fn decide(engine: &PermissionEngine, mode: &str, url: &str) -> PermissionDecision {
    let tool = WebFetchTool::new();
    let request = build_permission_request(
        "s1",
        mode,
        tool.descriptor(),
        &json!({ "url": url }),
        Path::new("/tmp/project"),
        &rb_tools::scope::ScopeRoots::new(Path::new("/tmp/project"), &[], None),
    )
    .expect("request");
    engine.evaluate(request, mode).expect("evaluate")
}

fn effect(engine: &PermissionEngine, mode: &str, url: &str) -> PermissionEffect {
    decide(engine, mode, url).effect
}

#[test]
fn web_search_has_its_own_approval_and_plan_deny() {
    let (_host, engine) = bundled_engine();
    let search = rb_tools::web_search::WebSearchTool::default();
    let cwd = Path::new("/tmp/project");
    let args = json!({"query":"public terms"});
    let decide_search = |mode: &str| {
        let request = build_permission_request(
            "s1",
            mode,
            search.descriptor(),
            &args,
            cwd,
            &rb_tools::scope::ScopeRoots::new(cwd, &[], None),
        )
        .unwrap();
        assert_eq!(request.tool, ToolName::WebSearch);
        engine.evaluate(request, mode).unwrap().effect
    };
    assert_eq!(decide_search("regular"), PermissionEffect::Ask);
    assert_eq!(decide_search("dangerous"), PermissionEffect::Allow);
    assert_eq!(decide_search("plan"), PermissionEffect::Deny);
    engine.add_session_rule(PermissionEngine::synthesize_allow_rule(
        &ToolName::WebSearch,
        &args,
        cwd,
        AllowSource::Session,
        rb_schema::approval::GrantBreadth::Exact,
    ));
    assert_eq!(decide_search("regular"), PermissionEffect::Allow);
    assert_eq!(decide_search("plan"), PermissionEffect::Deny);
    assert_eq!(
        effect(&engine, "regular", "https://example.com/"),
        PermissionEffect::Ask
    );
}

#[test]
fn plan_mode_denies_a_fetch_and_says_why() {
    let (_host, engine) = bundled_engine();
    let decision = decide(&engine, "plan", "https://example.com/");
    assert_eq!(decision.effect, PermissionEffect::Deny);
    assert_eq!(
        decision.reason.as_deref(),
        Some("web access is blocked in plan mode")
    );
    assert_eq!(decision.matched_rules, vec!["rule.deny-web-fetch-in-plan"]);
}

#[test]
fn regular_mode_asks_and_dangerous_mode_lets_a_fetch_through() {
    let (_host, engine) = bundled_engine();
    for (mode, expected) in [
        ("regular", PermissionEffect::Ask),
        ("dangerous", PermissionEffect::Allow),
    ] {
        assert_eq!(
            effect(&engine, mode, "https://example.com/"),
            expected,
            "{mode}"
        );
    }
}

#[test]
fn approving_a_host_for_the_session_opens_that_host_only() {
    let (_host, engine) = bundled_engine();
    engine.add_session_rule(PermissionEngine::synthesize_allow_rule(
        &ToolName::WebFetch,
        &json!({ "url": "https://docs.rs/serde" }),
        std::path::Path::new("/work"),
        AllowSource::Session,
        rb_schema::approval::GrantBreadth::Exact,
    ));
    assert_eq!(
        effect(&engine, "regular", "https://docs.rs/tokio"),
        PermissionEffect::Allow
    );
    assert_eq!(
        effect(&engine, "regular", "https://crates.io/"),
        PermissionEffect::Ask
    );
}

#[test]
fn a_user_domain_rule_allows_a_host_in_regular_mode_and_asks_for_the_rest() {
    let (host, engine) = bundled_engine();
    let init = scratch_dir().join("webfetch-init.lua");
    std::fs::write(
        &init,
        r#"
        rb.permissions.get_mode("regular"):allow({
          id = "allow-docs",
          when = { tool = "web_fetch", domain = "Docs.RS" },
        })
        "#,
    )
    .expect("write init");
    host.load_user_init(&init).expect("init loads");

    assert_eq!(
        effect(&engine, "regular", "https://docs.rs/serde"),
        PermissionEffect::Allow
    );
    assert_eq!(
        effect(&engine, "regular", "https://api.docs.rs/"),
        PermissionEffect::Ask
    );
    assert_eq!(
        effect(&engine, "regular", "https://example.com/"),
        PermissionEffect::Ask
    );
}

#[test]
fn a_user_allow_rule_does_not_open_a_fetch_in_plan_mode() {
    let (host, engine) = bundled_engine();
    let init = scratch_dir().join("webfetch-init.lua");
    std::fs::write(
        &init,
        r#"
        rb.permissions.get_mode("plan"):allow({
          id = "allow-docs-in-plan",
          when = { tool = "web_fetch", domain = "docs.rs" },
        })
        "#,
    )
    .expect("write init");
    host.load_user_init(&init).expect("init loads");

    assert_eq!(
        effect(&engine, "plan", "https://docs.rs/serde"),
        PermissionEffect::Deny
    );
}
