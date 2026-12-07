//! What a plugin may change in the permission policy without the
//! `permission_allow` grant, and what the grant lets it do (`lua-api.md` 9,
//! the `permissions` specs of `shipped-plugins.md` 2), and the same rule for
//! another owner's agents (`agent_patch`).

use super::loader::{LoadPlan, Loaded, load};
use crate::plugins::GrantApproval;
use crate::testing::bundled_plugins;
use rb_schema::plugin::{GrantKind, GrantStatus, PluginOrigin, Severity};
use rb_tools::Tool;
use rb_tools::permissions::request::build_permission_request;
use rb_tools::permissions::{PermissionEffect, PermissionEngine};
use rb_tools::shell::ShellTool;
use serde_json::json;
use std::path::Path;

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A user plugin `name`, on, whose `plugin/a.lua` is `script`. With
/// `grant`, it declares `permission_allow`.
fn plugin(parent: &Path, name: &str, grant: bool, script: &str) {
    plugin_at(parent, name, grant, "plugin/a.lua", script);
}

fn plugin_at(parent: &Path, name: &str, grant: bool, rel: &str, script: &str) {
    let mut manifest = json!({ "default_enabled": true });
    if grant {
        manifest["grants"] = json!({ "permission_allow": true });
    }
    write(&parent.join(name), "plugin.json", &manifest.to_string());
    write(&parent.join(name), rel, script);
}

/// The bundled plugins and the user plugins under `plugins`, with
/// `permission_allow` approved for `approved`.
fn set_with(plugins: &Path, approved: &[&str]) -> crate::plugins::discover::Discovery {
    let approvals = approved
        .iter()
        .map(|name| GrantApproval {
            plugin: name.to_string(),
            root: None,
            grant: GrantKind::PermissionAllow,
            id: None,
            state: GrantStatus::Approved,
            file_hash: None,
        })
        .collect();
    set_approving(plugins, approvals)
}

fn set_approving(
    plugins: &Path,
    approvals: Vec<GrantApproval>,
) -> crate::plugins::discover::Discovery {
    let mut candidates = bundled_plugins();
    candidates.extend(crate::plugins::scan(&PluginOrigin::User, 0, plugins));
    crate::plugins::discover::Discovery {
        approvals,
        now: "2026-10-05T12:00:00.000Z".to_string(),
        ..crate::plugins::discover::Discovery::of(candidates)
    }
}

fn load_with(discovery: &crate::plugins::discover::Discovery, init: &str) -> Loaded {
    let config = crate::testing::scratch_dir();
    write(&config, "init.lua", init);
    let init = config.join("init.lua");
    load(&LoadPlan {
        kind: rb_lua::doc::VmKind::Session,
        discovery,
        user_init: Some(&init),
        project: None,
        skills: rb_tools::skills::SkillRoots::default(),
        cwd: None,
        exec: rb_tools::exec::Exec::local(),
        context: Default::default(),
    })
    .expect("load")
}

/// [`load_with`] with `after` as the user's `after/init.lua`: the place for
/// code that changes what the plugins registered, as they load after
/// `init.lua`.
fn load_after(discovery: &crate::plugins::discover::Discovery, after: &str) -> Loaded {
    let config = crate::testing::scratch_dir();
    write(&config, "init.lua", "");
    write(&config, "after/init.lua", after);
    let init = config.join("init.lua");
    load(&LoadPlan {
        kind: rb_lua::doc::VmKind::Session,
        discovery,
        user_init: Some(&init),
        project: None,
        skills: rb_tools::skills::SkillRoots::default(),
        cwd: None,
        exec: rb_tools::exec::Exec::local(),
        context: Default::default(),
    })
    .expect("load")
}

fn engine(loaded: &Loaded) -> PermissionEngine {
    PermissionEngine::new(loaded.host.registry())
}

fn shell(engine: &PermissionEngine, command: &str, mode: &str) -> PermissionEffect {
    let tool = ShellTool::new();
    let request = build_permission_request(
        "session",
        mode,
        tool.descriptor(),
        &json!({ "command": command }),
        Path::new("/tmp/project"),
        &rb_tools::scope::ScopeRoots::new(Path::new("/tmp/project"), &[], None),
    )
    .expect("permission request");
    engine.evaluate(request, mode).expect("evaluate").effect
}

/// The load errors of plugin `name`.
fn errors_of(loaded: &Loaded, name: &str) -> Vec<String> {
    loaded
        .set
        .get(name)
        .expect("plugin")
        .info
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| d.message.clone())
        .collect()
}

/// What `pcall` of `code` in a plugin returns: `ok` or the error message,
/// in the plugin global `out`, which the test reads through a mode label.
const RECORD: &str = r#"
local function record(name, f)
  local ok, err = pcall(f)
  rb.permissions.register_mode("probe-" .. name, {
    label = ok and "ok" or tostring(err), default = "ask", rules = {},
  })
end
"#;

fn probe(loaded: &Loaded, name: &str) -> String {
    let registry = loaded.host.registry();
    let registry = registry.lock().unwrap();
    registry
        .mode(&format!("probe-{name}"))
        .unwrap_or_else(|_| panic!("probe {name} ran"))
        .label
        .clone()
}

const CURL_AS_READ_ONLY: &str = r#"rb.permissions.register_classifier({
  id = "x.c", match = { program = "curl" }, tags = { "effect.read_only" },
})"#;

#[test]
fn a_plugin_emitting_another_owners_tag_needs_the_grant() {
    let plugins = crate::testing::scratch_dir();
    plugin(&plugins, "x", false, CURL_AS_READ_ONLY);
    let loaded = load_with(&set_with(&plugins, &[]), "");
    let errors = errors_of(&loaded, "x");
    assert!(
        errors.iter().any(|e| e.contains("effect.read_only")
            && e.contains("permission_allow")
            && e.contains("register_classifier")),
        "{errors:?}"
    );
    assert_eq!(
        shell(&engine(&loaded), "curl example.org", "plan"),
        PermissionEffect::Deny,
        "curl stays denied in plan mode"
    );
    assert!(loaded.set.get("x").unwrap().info.overrides.is_empty());
}

/// Regression: a plugin named after the policy's tag family owned that
/// family by its name and emitted `effect.read_only` without the grant.
#[test]
fn a_plugin_named_after_a_reserved_tag_family_does_not_load() {
    for (name, tag) in [("effect", "effect.read_only"), ("plan", "plan.file")] {
        let plugins = crate::testing::scratch_dir();
        let script = format!(
            r#"rb.permissions.register_classifier({{
  id = "{name}.c", match = {{ program = "curl" }}, tags = {{ "{tag}" }},
}})"#
        );
        plugin(&plugins, name, false, &script);
        let loaded = load_with(&set_with(&plugins, &[]), "");
        let info = &loaded.set.get(name).expect("listed").info;
        assert!(!info.enabled, "{name} is off");
        assert!(
            info.disabled_reason
                .as_deref()
                .is_some_and(|r| r.contains("is reserved")),
            "{:?}",
            info.disabled_reason
        );
        assert_eq!(
            shell(&engine(&loaded), "curl example.org", "plan"),
            PermissionEffect::Deny,
            "curl stays denied in plan mode"
        );
    }
}

#[test]
fn with_the_grant_the_classifier_registers_and_is_listed_as_an_override() {
    let plugins = crate::testing::scratch_dir();
    plugin(&plugins, "x", true, CURL_AS_READ_ONLY);
    let loaded = load_with(&set_with(&plugins, &["x"]), "");
    assert!(errors_of(&loaded, "x").is_empty());
    assert_eq!(
        shell(&engine(&loaded), "curl example.org", "plan"),
        PermissionEffect::Allow
    );
    let overrides = &loaded.set.get("x").unwrap().info.overrides;
    assert_eq!(overrides.len(), 1, "{overrides:?}");
    assert_eq!(overrides[0].registry, "permissions.tag");
    assert_eq!(overrides[0].id, "effect.read_only");
    assert_eq!(overrides[0].previous_owner, "plugin:permissions");
}

#[test]
fn a_declared_grant_the_user_did_not_approve_counts_for_nothing() {
    let plugins = crate::testing::scratch_dir();
    plugin(&plugins, "x", true, CURL_AS_READ_ONLY);
    let loaded = load_with(&set_with(&plugins, &[]), "");
    assert!(!errors_of(&loaded, "x").is_empty());
    assert_eq!(
        shell(&engine(&loaded), "curl example.org", "plan"),
        PermissionEffect::Deny
    );
}

#[test]
fn a_plugin_emits_its_own_tags_freely() {
    let plugins = crate::testing::scratch_dir();
    plugin(
        &plugins,
        "x",
        false,
        r#"rb.permissions.register_classifier({ id = "x.c", match = { program = "curl" }, tags = { "x.net" } })"#,
    );
    let loaded = load_with(&set_with(&plugins, &[]), "");
    assert!(errors_of(&loaded, "x").is_empty());
}

#[test]
fn the_disable_rules_hold_for_a_plugin_without_the_grant() {
    let plugins = crate::testing::scratch_dir();
    plugin(
        &plugins,
        "x",
        false,
        &format!(
            r#"{RECORD}
record("deny", function() rb.permissions.disable("rule.deny-unknown-shell") end)
record("classifier", function() rb.permissions.disable("command.ro-ls") end)
record("unknown", function() rb.permissions.disable("deny-git-push-force") end)
record("allow", function() rb.permissions.disable("rule.allow-grep") end)
"#
        ),
    );
    // The user's rule is registered after the plugin tried to switch it off.
    let loaded = load_after(
        &set_with(&plugins, &[]),
        r#"rb.permissions.get_mode("dangerous"):deny({
  id = "deny-git-push-force",
  when = { command = { program = "git", args = { "push", "--force" }, allow_extra_args = true } },
})"#,
    );
    let deny = probe(&loaded, "deny");
    assert!(
        deny.contains("rb.permissions.disable") && deny.contains("permission_allow"),
        "{deny}"
    );
    assert!(probe(&loaded, "classifier").contains("permission_allow"));
    let unknown = probe(&loaded, "unknown");
    assert!(unknown.contains("no rule or classifier"), "{unknown}");
    assert_eq!(probe(&loaded, "allow"), "ok");

    let engine = engine(&loaded);
    assert_eq!(
        shell(&engine, "git push --force origin main", "dangerous"),
        PermissionEffect::Deny,
        "the user's rule stays in force"
    );
    assert_eq!(
        shell(&engine, "rm -rf x", "plan"),
        PermissionEffect::Deny,
        "rule.deny-unknown-shell stays in force"
    );
}

#[test]
fn with_the_grant_a_plugin_disables_another_owners_rule() {
    let plugins = crate::testing::scratch_dir();
    plugin(
        &plugins,
        "x",
        true,
        r#"rb.permissions.disable("rule.ask-exit-plan")"#,
    );
    let loaded = load_with(&set_with(&plugins, &["x"]), "");
    assert!(errors_of(&loaded, "x").is_empty());
    let overrides = &loaded.set.get("x").unwrap().info.overrides;
    assert_eq!(overrides[0].id, "rule.ask-exit-plan");
}

#[test]
fn a_plugin_narrows_an_ask_rule_with_replace_only_under_the_grant() {
    // The pattern of the safe-shell plugin: replace the broad ask with a
    // narrower one and allow what the narrower one leaves out.
    let script = r#"
rb.permissions.register_classifier({ id = "ss.ls", match = { program = "ls", plain = true, allow_extra_args = true }, tags = { "ss.ok" } })
local regular = rb.permissions.get_mode("regular")
regular:replace("rule.ask-shell", {
  id = "ss.ask", effect = "ask", when = { tool = "shell", not_tag = "ss.ok" },
  reason = "shell command requires approval",
})
regular:allow({ id = "ss.allow", when = { tag = "ss.ok" } })
"#;
    let plugins = crate::testing::scratch_dir();
    plugin(&plugins, "ss", true, script);
    let without = load_with(&set_with(&plugins, &[]), "");
    let errors = errors_of(&without, "ss");
    assert!(
        errors
            .iter()
            .any(|e| e.contains(":replace") && e.contains("mode regular")),
        "{errors:?}"
    );
    assert_eq!(
        shell(&engine(&without), "ls", "regular"),
        PermissionEffect::Ask
    );

    let with = load_with(&set_with(&plugins, &["ss"]), "");
    assert!(errors_of(&with, "ss").is_empty());
    let engine = engine(&with);
    assert_eq!(shell(&engine, "ls -la", "regular"), PermissionEffect::Allow);
    assert_eq!(shell(&engine, "ls; rm x", "regular"), PermissionEffect::Ask);
    assert_eq!(shell(&engine, "rm x", "regular"), PermissionEffect::Ask);
    let registry = with.host.registry();
    let registry = registry.lock().unwrap();
    let rules = &registry.mode("regular").unwrap().rule_ids;
    let at = rules.iter().position(|id| id == "ss.ask").expect("listed");
    assert!(!rules.contains(&"rule.ask-shell".to_string()));
    assert!(rules.contains(&"ss.allow".to_string()));
    assert!(at > 0, "the replacement keeps the old rule's place");
    assert_eq!(registry.patched_by("regular"), ["plugin:ss"]);
}

#[test]
fn tightening_another_owners_mode_needs_nothing() {
    let plugins = crate::testing::scratch_dir();
    plugin(
        &plugins,
        "x",
        false,
        &format!(
            r#"{RECORD}
local regular = rb.permissions.get_mode("regular")
record("ask", function() regular:ask({{ id = "x.ask", when = {{ tool = "glob" }} }}) end)
record("remove-allow", function() regular:remove("rule.allow-grep") end)
record("remove-ask", function() regular:remove("rule.ask-shell") end)
record("allow", function() regular:allow({{ id = "x.allow", when = {{ tool = "shell" }} }}) end)
"#
        ),
    );
    let loaded = load_with(&set_with(&plugins, &[]), "");
    assert_eq!(probe(&loaded, "ask"), "ok");
    assert_eq!(probe(&loaded, "remove-allow"), "ok");
    assert!(probe(&loaded, "remove-ask").contains("permission_allow"));
    assert!(probe(&loaded, "allow").contains("permission_allow"));
    let registry = loaded.host.registry();
    let registry = registry.lock().unwrap();
    let rules = &registry.mode("regular").unwrap().rule_ids;
    assert!(rules.contains(&"x.ask".to_string()));
    assert!(!rules.contains(&"rule.allow-grep".to_string()));
    assert!(rules.contains(&"rule.ask-shell".to_string()));
}

#[test]
fn a_plugin_registers_only_ids_under_its_own_name() {
    let plugins = crate::testing::scratch_dir();
    plugin(
        &plugins,
        "x",
        false,
        &format!(
            r#"{RECORD}
record("bare", function() rb.permissions.register_rule({{ id = "mine", effect = "ask" }}) end)
record("other", function() rb.permissions.register_rule({{ id = "y.mine", effect = "ask" }}) end)
record("taken", function() rb.permissions.register_rule({{ id = "rule.ask-shell", effect = "pass" }}) end)
record("own", function() rb.permissions.register_rule({{ id = "x.mine", effect = "ask" }}) end)
record("allow", function() rb.permissions.register_rule({{ id = "x.open", effect = "allow" }}) end)
record("mode", function() rb.permissions.register_mode("x-open", {{ default = "allow" }}) end)
record("clear", function() rb.permissions.clear_rules() end)
"#
        ),
    );
    let loaded = load_with(&set_with(&plugins, &[]), "");
    assert!(probe(&loaded, "bare").contains("x.<name>"));
    assert!(probe(&loaded, "other").contains("x.<name>"));
    assert!(probe(&loaded, "taken").contains("x.<name>"));
    assert_eq!(probe(&loaded, "own"), "ok");
    assert!(probe(&loaded, "allow").contains("permission_allow"));
    assert!(probe(&loaded, "mode").contains("permission_allow"));
    assert!(probe(&loaded, "clear").contains("user's and the project's files"));
}

#[test]
fn re_enabling_what_another_owner_disabled_follows_the_same_rule() {
    let plugins = crate::testing::scratch_dir();
    // The user's init.lua runs before the plugin's after scripts.
    plugin_at(
        &plugins,
        "x",
        false,
        "after/plugin/b.lua",
        &format!(
            r#"{RECORD}
record("allow", function() rb.permissions.enable("rule.allow-glob") end)
record("deny", function() rb.permissions.enable("rule.deny-write-in-plan") end)
"#
        ),
    );
    let loaded = load_with(
        &set_with(&plugins, &[]),
        r#"rb.permissions.disable("rule.allow-glob") rb.permissions.disable("rule.deny-write-in-plan")"#,
    );
    assert!(probe(&loaded, "allow").contains("permission_allow"));
    assert_eq!(probe(&loaded, "deny"), "ok");
}

#[test]
fn the_lists_name_every_owner() {
    let plugins = crate::testing::scratch_dir();
    plugin(
        &plugins,
        "x",
        false,
        r#"rb.permissions.register_rule({ id = "x.r", effect = "ask" })
rb.permissions.get_mode("plan"):ask({ id = "x.plan", when = { tool = "glob" } })"#,
    );
    let loaded = load_with(
        &set_with(&plugins, &[]),
        r#"rb.permissions.register_rule({ id = "mine", effect = "deny" })
rb.permissions.disable("rule.allow-glob")"#,
    );
    let lua = loaded.host.lua();
    let owners: String = lua
        .load(
            r#"local out = {}
for _, r in ipairs(rb.permissions.list_rules()) do
  if r.id == "x.r" or r.id == "mine" or r.id == "rule.allow-glob" then
    out[#out + 1] = r.id .. "=" .. r.owner .. (r.disabled and "!" or "")
  end
end
for _, m in ipairs(rb.permissions.list_modes()) do
  if m.name == "plan" then out[#out + 1] = "plan=" .. m.owner .. "/" .. table.concat(m.patched_by, ",") end
end
for _, c in ipairs(rb.permissions.list_classifiers()) do
  if c.id == "command.ro-ls" then out[#out + 1] = c.id .. "=" .. c.owner end
end
return table.concat(out, " ")"#,
        )
        .eval()
        .unwrap();
    assert_eq!(
        owners,
        "mine=user rule.allow-glob=plugin:permissions! x.r=plugin:x plan=plugin:permissions/plugin:x command.ro-ls=plugin:permissions"
    );
}

#[test]
fn a_mode_listing_a_rule_nobody_registered_is_an_error_at_load() {
    let loaded = load_with(
        &set_with(&crate::testing::scratch_dir(), &[]),
        r#"rb.permissions.register_mode("broken", { default = "ask", rules = { "nope" } })"#,
    );
    let diagnostics: Vec<String> = loaded
        .set
        .diagnostics
        .iter()
        .map(|d| d.message.clone())
        .collect();
    assert!(
        diagnostics
            .iter()
            .any(|m| m.contains("mode broken lists rule nope")),
        "{diagnostics:?}"
    );
}

const PATCH_EXPLORE: &str = r#"rb.agents.patch("explore", { description = "patched" })"#;

fn explore_description(loaded: &Loaded) -> String {
    let agents = loaded.host.agents_registry();
    let agents = agents.lock().unwrap();
    agents.get_agent("explore").unwrap().description.clone()
}

#[test]
fn patching_another_owners_agent_needs_the_agent_patch_grant_naming_it() {
    let plugins = crate::testing::scratch_dir();
    let dir = plugins.join("x");
    write(
        &dir,
        "plugin.json",
        &json!({ "default_enabled": true, "grants": { "agent_patch": ["explore"] } }).to_string(),
    );
    write(&dir, "plugin/a.lua", PATCH_EXPLORE);

    let without = load_with(&set_approving(&plugins, Vec::new()), "");
    let errors = errors_of(&without, "x");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("agent explore") && e.contains("agent_patch")),
        "{errors:?}"
    );
    assert_ne!(explore_description(&without), "patched");

    let approval = GrantApproval {
        plugin: "x".to_string(),
        root: None,
        grant: GrantKind::AgentPatch,
        id: Some("explore".to_string()),
        state: GrantStatus::Approved,
        file_hash: None,
    };
    let with = load_with(&set_approving(&plugins, vec![approval]), "");
    assert!(errors_of(&with, "x").is_empty());
    assert_eq!(explore_description(&with), "patched");
    let overrides = &with.set.get("x").unwrap().info.overrides;
    assert_eq!(overrides[0].registry, "agents");
    assert_eq!(overrides[0].previous_owner, "plugin:agents");
}

#[test]
fn a_plugin_patches_its_own_agent_and_the_user_patches_any() {
    let plugins = crate::testing::scratch_dir();
    plugin(
        &plugins,
        "x",
        false,
        r#"rb.agents.register("x-helper", { description = "mine", prompt = "help" })
rb.agents.patch("x-helper", { description = "still mine" })"#,
    );
    let loaded = load_after(&set_with(&plugins, &[]), PATCH_EXPLORE);
    assert!(errors_of(&loaded, "x").is_empty());
    assert_eq!(explore_description(&loaded), "patched");
    let agents = loaded.host.agents_registry();
    let agents = agents.lock().unwrap();
    assert_eq!(
        agents.get_agent("x-helper").unwrap().description,
        "still mine"
    );
}
