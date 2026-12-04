use super::*;
use crate::plugins::prompt_files::replacement_hashes;
use crate::plugins::source::sha256_hex;
use serde_json::json;
use std::path::{Path, PathBuf};

const NOW: &str = "2026-10-05T12:00:00.000Z";

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A plugin directory `<root>/<name>` with a manifest. `extra` is merged into
/// `{"name": ..., "default_enabled": true}`.
fn plugin(root: &Path, name: &str, extra: Value) -> PathBuf {
    let mut manifest = json!({ "name": name, "default_enabled": true });
    for (key, value) in extra.as_object().expect("an object") {
        manifest[key] = value.clone();
    }
    let dir = root.join(name);
    write(&dir, "plugin.json", &manifest.to_string());
    dir
}

fn at(origin: PluginOrigin, root_index: u32, dir: &Path) -> Candidate {
    Candidate::dir(origin, root_index, dir)
}

fn inputs(candidates: Vec<Candidate>, layers: Vec<EnableLayer>) -> ResolveInputs {
    ResolveInputs {
        candidates,
        layers,
        approvals: Vec::new(),
        api_level: 1,
        now: NOW.to_string(),
    }
}

/// A layer as a spec folds one: `{ name: true | false | { enabled?,
/// hook_timeout_max_ms? } }`.
fn layer(which: ConfigLayer, plugins: Value) -> EnableLayer {
    let mut layer = EnableLayer::empty(which);
    for (name, value) in plugins.as_object().expect("an object") {
        let entry = match value {
            Value::Bool(flag) => EnableEntry {
                enabled: Some(*flag),
                ..EnableEntry::default()
            },
            Value::Object(fields) => EnableEntry {
                enabled: fields.get("enabled").and_then(Value::as_bool),
                hook_timeout_max_ms: fields.get("hook_timeout_max_ms").and_then(Value::as_u64),
                ..EnableEntry::default()
            },
            other => panic!("not a layer entry: {other}"),
        };
        layer.entries.insert(name.clone(), entry);
    }
    layer
}

fn names(set: &ResolvedSet) -> Vec<&str> {
    set.loaded().map(ResolvedPlugin::name).collect()
}

fn info<'a>(set: &'a ResolvedSet, name: &str) -> &'a PluginInfo {
    &set.get(name)
        .unwrap_or_else(|| panic!("no plugin {name}"))
        .info
}

fn messages(info: &PluginInfo) -> Vec<&str> {
    info.diagnostics
        .iter()
        .map(|d| d.message.as_str())
        .collect()
}

#[test]
fn plugins_load_dependencies_first() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(tmp.path(), "app", json!({ "depends": { "lib": ">=1" } }));
    let b = plugin(
        tmp.path(),
        "lib",
        json!({ "version": "1.2.0", "depends": { "core": ">=1" } }),
    );
    let c = plugin(tmp.path(), "core", json!({ "version": "1.0.0" }));
    // Offered in the order that is wrong on purpose.
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::User, 0, &a),
            at(PluginOrigin::User, 0, &b),
            at(PluginOrigin::User, 0, &c),
        ],
        vec![],
    ));
    assert_eq!(names(&set), ["core", "lib", "app"]);
    assert_eq!(set.error_count(), 0, "{:?}", set.all_diagnostics());
}

#[test]
fn ties_load_the_lower_root_first_then_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let session = plugin(tmp.path(), "aaa", json!({}));
    let user_b = plugin(&tmp.path().join("u"), "bbb", json!({}));
    let user_a = plugin(&tmp.path().join("u"), "ccc", json!({}));
    let bundled = plugin(&tmp.path().join("b"), "zzz", json!({}));
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::Session, 0, &session),
            at(PluginOrigin::User, 0, &user_a),
            at(PluginOrigin::User, 0, &user_b),
            at(PluginOrigin::Bundled, 0, &bundled),
        ],
        vec![],
    ));
    assert_eq!(names(&set), ["zzz", "bbb", "ccc", "aaa"]);
}

#[test]
fn an_optional_dependency_orders_the_plugin_after_it_only_when_present() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(
        tmp.path(),
        "aaa",
        json!({ "optional_depends": { "zzz": ">=1" } }),
    );
    let z = plugin(tmp.path(), "zzz", json!({ "version": "1.0.0" }));
    let both = resolve(&inputs(
        vec![at(PluginOrigin::User, 0, &a), at(PluginOrigin::User, 0, &z)],
        vec![],
    ));
    assert_eq!(names(&both), ["zzz", "aaa"]);
    let alone = resolve(&inputs(vec![at(PluginOrigin::User, 0, &a)], vec![]));
    assert_eq!(names(&alone), ["aaa"], "absent is fine");
    assert_eq!(alone.error_count(), 0);
}

#[test]
fn an_optional_dependency_that_is_present_must_fit_its_range() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(
        tmp.path(),
        "aaa",
        json!({ "optional_depends": { "zzz": ">=2" } }),
    );
    let z = plugin(tmp.path(), "zzz", json!({ "version": "1.0.0" }));
    let set = resolve(&inputs(
        vec![at(PluginOrigin::User, 0, &a), at(PluginOrigin::User, 0, &z)],
        vec![],
    ));
    assert_eq!(names(&set), ["zzz"]);
    assert!(
        info(&set, "aaa")
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("when it is present")
    );
}

#[test]
fn a_higher_root_replaces_a_same_named_plugin_and_lists_the_lower_copies() {
    let tmp = tempfile::tempdir().unwrap();
    let bundled = plugin(
        &tmp.path().join("bundled"),
        "perms",
        json!({ "version": "1.0.0" }),
    );
    let user = plugin(
        &tmp.path().join("user"),
        "perms",
        json!({ "version": "2.0.0" }),
    );
    let project = plugin(
        &tmp.path().join("project"),
        "perms",
        json!({ "version": "3.0.0" }),
    );
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::Bundled, 0, &bundled),
            at(PluginOrigin::User, 0, &user),
            at(
                PluginOrigin::Project {
                    dir: "/w/.rustbucket".into(),
                },
                0,
                &project,
            ),
        ],
        vec![],
    ));
    assert_eq!(set.plugins.len(), 1, "one plugin per name");
    let perms = info(&set, "perms");
    assert_eq!(perms.version, "3.0.0");
    assert_eq!(
        perms.origin,
        PluginOrigin::Project {
            dir: "/w/.rustbucket".into()
        }
    );
    assert_eq!(
        perms.shadowed,
        [user.display().to_string(), bundled.display().to_string()],
        "the nearest lower copy first"
    );
}

#[test]
fn a_nearer_project_root_replaces_a_farther_one() {
    let tmp = tempfile::tempdir().unwrap();
    let far = plugin(&tmp.path().join("far"), "p", json!({ "version": "1.0.0" }));
    let near = plugin(&tmp.path().join("near"), "p", json!({ "version": "2.0.0" }));
    let origin = |dir: &str| PluginOrigin::Project { dir: dir.into() };
    let set = resolve(&inputs(
        vec![at(origin("far"), 0, &far), at(origin("near"), 1, &near)],
        vec![],
    ));
    assert_eq!(info(&set, "p").version, "2.0.0");
    assert_eq!(info(&set, "p").shadowed.len(), 1);
}

#[test]
fn two_plugins_of_one_name_in_one_root_are_an_error_naming_both_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let one = plugin(&tmp.path().join("one"), "twin", json!({}));
    let two = plugin(&tmp.path().join("two"), "twin", json!({}));
    let lower = plugin(&tmp.path().join("lower"), "twin", json!({}));
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::Session, 0, &one),
            at(PluginOrigin::Session, 0, &two),
            at(PluginOrigin::User, 0, &lower),
        ],
        vec![],
    ));
    assert!(
        names(&set).is_empty(),
        "neither loads, and the lower copy stays shadowed"
    );
    assert_eq!(set.plugins.len(), 2);
    for plugin in &set.plugins {
        let message = messages(&plugin.info).join(" ");
        assert!(message.contains(&one.display().to_string()), "{message}");
        assert!(message.contains(&two.display().to_string()), "{message}");
        assert!(plugin.info.diagnostics[0].is_error());
    }
}

#[test]
fn the_api_range_is_checked_against_the_level() {
    let tmp = tempfile::tempdir().unwrap();
    let future = plugin(tmp.path(), "future", json!({ "api": ">=2" }));
    let past = plugin(tmp.path(), "past", json!({ "api": ">=1, <2" }));
    let none = plugin(tmp.path(), "none", json!({}));
    let mut input = inputs(
        vec![
            at(PluginOrigin::User, 0, &future),
            at(PluginOrigin::User, 0, &past),
            at(PluginOrigin::User, 0, &none),
        ],
        vec![],
    );
    let set = resolve(&input);
    assert_eq!(names(&set), ["none", "past"]);
    assert!(
        info(&set, "future")
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("API level")
    );
    input.api_level = 2;
    assert_eq!(
        names(&resolve(&input)),
        ["future", "none"],
        "level 2 admits >=2 and drops <2"
    );
}

#[test]
fn a_plugin_that_conflicts_with_an_enabled_one_is_disabled_and_says_which() {
    let tmp = tempfile::tempdir().unwrap();
    let one = plugin(tmp.path(), "alpha", json!({ "conflicts": ["beta"] }));
    let two = plugin(tmp.path(), "beta", json!({}));
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::User, 0, &one),
            at(PluginOrigin::User, 0, &two),
        ],
        vec![],
    ));
    assert_eq!(names(&set), ["beta"]);
    assert!(
        info(&set, "alpha")
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("conflicts with the enabled plugin beta")
    );
    // With beta off in config, nothing conflicts.
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::User, 0, &one),
            at(PluginOrigin::User, 0, &two),
        ],
        vec![layer(ConfigLayer::User, json!({ "beta": false }))],
    ));
    assert_eq!(names(&set), ["alpha"]);
}

#[test]
fn a_conflict_with_a_plugin_that_a_missing_dependency_drops_does_not_count() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(tmp.path(), "a", json!({ "conflicts": ["c"] }));
    let c = plugin(tmp.path(), "c", json!({ "depends": { "x": ">=0" } }));
    // The outcome does not depend on which of the two is checked first.
    for order in [[&a, &c], [&c, &a]] {
        let set = resolve(&inputs(
            order
                .iter()
                .map(|dir| at(PluginOrigin::User, 0, dir))
                .collect(),
            vec![],
        ));
        assert_eq!(names(&set), ["a"], "a stays: c never loads");
        let reason = info(&set, "c").disabled_reason.as_deref().unwrap();
        assert!(reason.contains("depends on x"), "{reason}");
    }
}

#[test]
fn a_missing_dependency_is_a_diagnostic_and_takes_its_dependents_with_it() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(tmp.path(), "top", json!({ "depends": { "mid": ">=0" } }));
    let b = plugin(tmp.path(), "mid", json!({ "depends": { "gone": ">=0" } }));
    let c = plugin(tmp.path(), "fine", json!({}));
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::User, 0, &a),
            at(PluginOrigin::User, 0, &b),
            at(PluginOrigin::User, 0, &c),
        ],
        vec![],
    ));
    assert_eq!(names(&set), ["fine"]);
    let mid = info(&set, "mid");
    assert_eq!(
        mid.disabled_reason.as_deref(),
        Some("depends on gone, which is not installed")
    );
    assert!(mid.diagnostics[0].is_error());
    assert_eq!(mid.diagnostics[0].phase, Phase::Resolve);
    let top = info(&set, "top");
    assert!(
        top.disabled_reason
            .as_deref()
            .unwrap()
            .starts_with("depends on mid, which is not loaded: depends on gone"),
        "{:?}",
        top.disabled_reason
    );
}

#[test]
fn a_dependency_that_is_disabled_by_config_disables_its_dependents() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(tmp.path(), "app", json!({ "depends": { "lib": ">=0" } }));
    let b = plugin(tmp.path(), "lib", json!({}));
    let set = resolve(&inputs(
        vec![at(PluginOrigin::User, 0, &a), at(PluginOrigin::User, 0, &b)],
        vec![layer(ConfigLayer::User, json!({ "lib": false }))],
    ));
    assert!(names(&set).is_empty());
    assert!(
        info(&set, "app")
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("disabled in the user config")
    );
}

#[test]
fn a_dependency_range_that_fails_shows_every_dependents_range() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(
        tmp.path(),
        "wants-two",
        json!({ "depends": { "lib": ">=2" } }),
    );
    let b = plugin(
        tmp.path(),
        "wants-one",
        json!({ "depends": { "lib": ">=1, <2" } }),
    );
    let lib = plugin(tmp.path(), "lib", json!({ "version": "1.5.0" }));
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::User, 0, &a),
            at(PluginOrigin::User, 0, &b),
            at(PluginOrigin::User, 0, &lib),
        ],
        vec![],
    ));
    assert_eq!(names(&set), ["lib", "wants-one"]);
    let reason = info(&set, "wants-two").disabled_reason.clone().unwrap();
    assert!(reason.contains("needs lib >=2"), "{reason}");
    assert!(reason.contains("version 1.5.0"), "{reason}");
    assert!(reason.contains("wants-one asks"), "{reason}");
}

#[test]
fn a_cycle_names_every_member_and_loads_none_of_them() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(tmp.path(), "a", json!({ "depends": { "b": ">=0" } }));
    let b = plugin(tmp.path(), "b", json!({ "depends": { "c": ">=0" } }));
    let c = plugin(tmp.path(), "c", json!({ "depends": { "a": ">=0" } }));
    let tail = plugin(tmp.path(), "tail", json!({ "depends": { "a": ">=0" } }));
    let free = plugin(tmp.path(), "free", json!({}));
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::User, 0, &a),
            at(PluginOrigin::User, 0, &b),
            at(PluginOrigin::User, 0, &c),
            at(PluginOrigin::User, 0, &tail),
            at(PluginOrigin::User, 0, &free),
        ],
        vec![],
    ));
    assert_eq!(names(&set), ["free"]);
    for member in ["a", "b", "c"] {
        assert_eq!(
            info(&set, member).disabled_reason.as_deref(),
            Some("dependency cycle: a, b, c")
        );
    }
    assert!(
        info(&set, "tail")
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("cycle")
    );
    assert_eq!(set.error_count(), 4);
}

#[test]
fn a_plugin_that_depends_on_itself_is_a_manifest_error() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(tmp.path(), "loop", json!({ "depends": { "loop": ">=0" } }));
    let set = resolve(&inputs(vec![at(PluginOrigin::User, 0, &a)], vec![]));
    assert!(names(&set).is_empty());
    assert!(messages(info(&set, "loop"))[0].contains("cannot depend on itself"));
}

#[test]
fn enablement_follows_the_highest_layer_that_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let off = plugin(
        tmp.path(),
        "off-by-default",
        json!({ "default_enabled": false }),
    );
    let on = plugin(tmp.path(), "on-by-default", json!({}));
    let candidates = || {
        vec![
            at(PluginOrigin::User, 0, &off),
            at(PluginOrigin::User, 0, &on),
        ]
    };
    let set = resolve(&inputs(candidates(), vec![]));
    assert_eq!(names(&set), ["on-by-default"]);
    assert!(
        info(&set, "off-by-default")
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains(r#"rb.plugins.setup({ spec = { "off-by-default" } })"#),
        "the reason names how to turn it on"
    );

    let set = resolve(&inputs(
        candidates(),
        vec![layer(
            ConfigLayer::User,
            json!({ "off-by-default": true, "on-by-default": false }),
        )],
    ));
    assert_eq!(names(&set), ["off-by-default"]);

    // The project layer overrides the user's, the command line both.
    let set = resolve(&inputs(
        candidates(),
        vec![
            layer(ConfigLayer::User, json!({ "off-by-default": true })),
            layer(ConfigLayer::Project, json!({ "off-by-default": false })),
        ],
    ));
    assert!(names(&set).contains(&"on-by-default") && !names(&set).contains(&"off-by-default"));
    let set = resolve(&inputs(
        candidates(),
        vec![
            layer(ConfigLayer::User, json!({ "off-by-default": true })),
            layer(ConfigLayer::Project, json!({ "off-by-default": false })),
            layer(ConfigLayer::Cli, json!({ "off-by-default": true })),
        ],
    ));
    assert!(names(&set).contains(&"off-by-default"));
}

#[test]
fn an_entry_without_enabled_leaves_enablement_to_the_other_layers() {
    let tmp = tempfile::tempdir().unwrap();
    let p = plugin(
        tmp.path(),
        "p",
        json!({ "default_enabled": false, "config": { "n": { "type": "integer", "default": 1 } } }),
    );
    let set = resolve(&inputs(
        vec![at(PluginOrigin::User, 0, &p)],
        vec![
            layer(ConfigLayer::User, json!({ "p": { "enabled": true } })),
            layer(ConfigLayer::Project, json!({ "p": {} })),
        ],
    ));
    assert_eq!(
        names(&set),
        ["p"],
        "the project entry says nothing about enablement"
    );
    // The set's options are the manifest's defaults: a spec's go on top in
    // the loader.
    assert_eq!(info(&set, "p").opts, json!({ "n": 1 }));
    assert_eq!(info(&set, "p").base_opts, json!({ "n": 1 }));
}

#[test]
fn the_runtime_and_session_plugins_default_on_the_others_off() {
    let tmp = tempfile::tempdir().unwrap();
    let mut dirs = Vec::new();
    for (name, origin) in [
        ("runtime-one", PluginOrigin::Runtime),
        ("bundled-one", PluginOrigin::Bundled),
        ("session-one", PluginOrigin::Session),
        ("user-one", PluginOrigin::User),
        (
            "installed-one",
            PluginOrigin::Installed { rev: "r1".into() },
        ),
        (
            "project-one",
            PluginOrigin::Project {
                dir: "/w/.rustbucket".into(),
            },
        ),
    ] {
        let dir = tmp.path().join(name);
        write(&dir, "plugin.json", &json!({ "name": name }).to_string());
        dirs.push(at(origin, 0, &dir));
    }
    let set = resolve(&inputs(dirs, vec![]));
    assert_eq!(names(&set), ["runtime-one", "session-one"]);
    let bundled = set.get("bundled-one").unwrap();
    assert!(
        bundled
            .info
            .disabled_reason
            .as_deref()
            .is_some_and(|why| why.contains("name it in the spec")),
        "{:?}",
        bundled.info.disabled_reason
    );
}

#[test]
fn a_directory_with_no_manifest_loads_under_its_name() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("bare");
    write(&dir, "plugin/a.lua", "");
    let set = resolve(&inputs(vec![at(PluginOrigin::Session, 0, &dir)], vec![]));
    let bare = info(&set, "bare");
    assert_eq!(bare.version, "0.0.0");
    assert!(bare.enabled);
    assert!(bare.halves.session && !bare.halves.ui);
    assert!(bare.capabilities == Default::default() && bare.grants.is_empty());
}

#[test]
fn a_manifest_that_does_not_parse_is_a_diagnostic_on_that_plugin_and_it_does_not_load() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("broken");
    write(&dir, "plugin.json", r#"{ "nmae": "x", "version": "one" }"#);
    let ok = plugin(tmp.path(), "fine", json!({}));
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::User, 0, &dir),
            at(PluginOrigin::User, 0, &ok),
        ],
        vec![],
    ));
    assert_eq!(names(&set), ["fine"]);
    let broken = info(&set, "broken");
    assert!(!broken.enabled);
    assert_eq!(broken.diagnostics.len(), 2);
    assert!(broken.diagnostics.iter().all(PluginDiagnostic::is_error));
    assert!(
        broken
            .diagnostics
            .iter()
            .all(|d| d.file.as_deref() == Some("plugin.json"))
    );
    assert!(
        broken
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("(and 1 more)")
    );
    assert_eq!(set.error_count(), 2);
}

#[test]
fn config_naming_a_missing_plugin_is_a_warning_without_a_plugin() {
    let tmp = tempfile::tempdir().unwrap();
    let p = plugin(tmp.path(), "p", json!({}));
    let set = resolve(&inputs(
        vec![at(PluginOrigin::User, 0, &p)],
        vec![layer(ConfigLayer::User, json!({ "tpyo": true }))],
    ));
    assert_eq!(set.diagnostics.len(), 1);
    assert_eq!(set.diagnostics[0].severity, Severity::Warning);
    assert!(set.diagnostics[0].message.contains("plugins.tpyo"));
    assert_eq!(set.diagnostics[0].layer, Layer::User);
}

#[test]
fn claim_layers_read_claims_and_report_what_they_cannot() {
    let layer = EnableLayer::claims(
        ConfigLayer::User,
        Some(&json!({
            "tool_replace:web_fetch": "mine",
            "ui_replace:panel:todo": "mine",
            "compact_summary": "mine",
            "x": 3,
            "wake": "mine",
            "tool_replace:": "mine",
            "tool_replace:y": 3
        })),
        NOW,
    );
    assert!(layer.entries.is_empty());
    assert_eq!(layer.claims["tool_replace:web_fetch"], "mine");
    assert_eq!(layer.claims["ui_replace:panel:todo"], "mine");
    assert_eq!(layer.claims["compact_summary"], "mine");
    assert_eq!(layer.claims.len(), 3);
    assert_eq!(layer.problems.len(), 4, "{:?}", layer.problems);
    assert!(
        layer
            .problems
            .iter()
            .all(|p| p.plugin.is_none() && p.layer == Layer::User)
    );
    let wrong = EnableLayer::claims(ConfigLayer::User, Some(&json!(1)), NOW);
    assert_eq!(wrong.problems.len(), 1);
}

#[test]
fn hook_timeout_ceilings_come_from_trusted_layers_only() {
    let tmp = tempfile::tempdir().unwrap();
    let p = plugin(tmp.path(), "p", json!({}));
    let resolve_with =
        |layers: Vec<EnableLayer>| resolve(&inputs(vec![at(PluginOrigin::User, 0, &p)], layers));
    let default = resolve_with(vec![]);
    assert_eq!(info(&default, "p").limits.hook_timeout_max_ms, 60_000);
    let user = resolve_with(vec![layer(
        ConfigLayer::User,
        json!({ "p": { "hook_timeout_max_ms": 180000 } }),
    )]);
    assert_eq!(info(&user, "p").limits.hook_timeout_max_ms, 180_000);
    let project = resolve_with(vec![layer(
        ConfigLayer::Project,
        json!({ "p": { "hook_timeout_max_ms": 180000 } }),
    )]);
    assert_eq!(
        info(&project, "p").limits.hook_timeout_max_ms,
        60_000,
        "a project file cannot raise it"
    );
    assert!(messages(info(&project, "p"))[0].contains("only the user's spec"));
    let high = resolve_with(vec![layer(
        ConfigLayer::User,
        json!({ "p": { "hook_timeout_max_ms": 9000000 } }),
    )]);
    assert_eq!(info(&high, "p").limits.hook_timeout_max_ms, 600_000);
}

fn grants_of(set: &ResolvedSet, name: &str) -> Vec<(GrantKind, Option<String>, GrantStatus)> {
    info(set, name)
        .grants
        .iter()
        .map(|g| (g.grant, g.id.clone(), g.state))
        .collect()
}

#[test]
fn a_grant_is_implicit_for_bundled_pending_until_approved_and_refused_when_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let bundled = plugin(
        &tmp.path().join("b"),
        "inbox",
        json!({ "grants": { "tool_replace": ["grep"], "wake": true } }),
    );
    let user = plugin(
        &tmp.path().join("u"),
        "mine",
        json!({ "grants": { "tool_replace": ["web_fetch"], "wake": true } }),
    );
    let mut input = inputs(
        vec![
            at(PluginOrigin::Bundled, 0, &bundled),
            at(PluginOrigin::User, 0, &user),
        ],
        vec![],
    );
    let set = resolve(&input);
    assert_eq!(
        grants_of(&set, "inbox"),
        [
            (
                GrantKind::ToolReplace,
                Some("grep".into()),
                GrantStatus::Implicit
            ),
            (GrantKind::Wake, None, GrantStatus::Implicit),
        ]
    );
    assert_eq!(
        grants_of(&set, "mine"),
        [
            (
                GrantKind::ToolReplace,
                Some("web_fetch".into()),
                GrantStatus::Pending
            ),
            (GrantKind::Wake, None, GrantStatus::Pending),
        ]
    );
    input.approvals = vec![
        GrantApproval {
            plugin: "mine".into(),
            root: None,
            grant: GrantKind::ToolReplace,
            id: Some("web_fetch".into()),
            state: GrantStatus::Approved,
            file_hash: None,
        },
        GrantApproval {
            plugin: "mine".into(),
            root: None,
            grant: GrantKind::Wake,
            id: None,
            state: GrantStatus::Refused,
            file_hash: None,
        },
        // An approval for another id says nothing about this one.
        GrantApproval {
            plugin: "mine".into(),
            root: None,
            grant: GrantKind::ToolReplace,
            id: Some("shell".into()),
            state: GrantStatus::Approved,
            file_hash: None,
        },
    ];
    let set = resolve(&input);
    assert_eq!(
        grants_of(&set, "mine"),
        [
            (
                GrantKind::ToolReplace,
                Some("web_fetch".into()),
                GrantStatus::Approved
            ),
            (GrantKind::Wake, None, GrantStatus::Refused),
        ]
    );
}

#[test]
fn a_changed_replacement_file_asks_again() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(
        tmp.path(),
        "voice",
        json!({ "grants": { "prompt_replace": ["core.base.communicating"] } }),
    );
    let text = "---\nreplaces: core.base.communicating\n---\nBe brief.\n";
    write(&dir, "prompts/brief.md", text);
    let hash = sha256_hex(text.as_bytes());
    let root = at(PluginOrigin::User, 0, &dir).path;
    let approve = |file_hash: Option<String>| GrantApproval {
        plugin: "voice".into(),
        root: Some(root.clone()),
        grant: GrantKind::PromptReplace,
        id: Some("core.base.communicating".into()),
        state: GrantStatus::Approved,
        file_hash,
    };
    let mut input = inputs(vec![at(PluginOrigin::User, 0, &dir)], vec![]);
    assert_eq!(
        replacement_hashes(&PluginRoot::Dir(dir.clone()))["core.base.communicating"],
        hash
    );

    input.approvals = vec![approve(Some(hash.clone()))];
    assert_eq!(
        grants_of(&resolve(&input), "voice")[0].2,
        GrantStatus::Approved
    );

    input.approvals = vec![approve(Some("0".repeat(64)))];
    assert_eq!(
        grants_of(&resolve(&input), "voice")[0].2,
        GrantStatus::Pending,
        "another hash"
    );
    input.approvals = vec![approve(None)];
    assert_eq!(
        grants_of(&resolve(&input), "voice")[0].2,
        GrantStatus::Pending,
        "no hash recorded"
    );

    write(&dir, "prompts/brief.md", &format!("{text}More.\n"));
    input.approvals = vec![approve(Some(hash))];
    assert_eq!(
        grants_of(&resolve(&input), "voice")[0].2,
        GrantStatus::Pending,
        "the file changed"
    );

    // A headless run's `--grant` records nothing and approves the file as
    // the run finds it.
    input.approvals =
        vec![GrantApproval::for_run("voice:prompt_replace:core.base.communicating").unwrap()];
    assert_eq!(
        grants_of(&resolve(&input), "voice")[0].2,
        GrantStatus::Approved
    );
}

#[test]
fn two_plugins_claiming_one_id_is_a_load_error_naming_both() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(
        tmp.path(),
        "fetch-a",
        json!({ "grants": { "tool_replace": ["web_fetch", "shell"] } }),
    );
    let b = plugin(
        tmp.path(),
        "fetch-b",
        json!({ "grants": { "tool_replace": ["web_fetch"] } }),
    );
    let c = plugin(
        tmp.path(),
        "other",
        json!({ "grants": { "tool_replace": ["grep"] } }),
    );
    let mut input = inputs(
        vec![
            at(PluginOrigin::User, 0, &a),
            at(PluginOrigin::User, 0, &b),
            at(PluginOrigin::User, 0, &c),
        ],
        vec![],
    );
    input.approvals = ["fetch-a", "fetch-b", "other"]
        .iter()
        .flat_map(|plugin| {
            ["web_fetch", "shell", "grep"]
                .iter()
                .map(move |id| GrantApproval {
                    plugin: plugin.to_string(),
                    root: None,
                    grant: GrantKind::ToolReplace,
                    id: Some(id.to_string()),
                    state: GrantStatus::Approved,
                    file_hash: None,
                })
        })
        .collect();
    let set = resolve(&input);
    assert_eq!(
        names(&set),
        ["fetch-a", "fetch-b", "other"],
        "the plugins still load"
    );
    for plugin in ["fetch-a", "fetch-b"] {
        let errors: Vec<&PluginDiagnostic> = info(&set, plugin)
            .diagnostics
            .iter()
            .filter(|d| d.is_error())
            .collect();
        assert_eq!(errors.len(), 1, "{plugin}");
        assert!(
            errors[0].message.contains("tool_replace:web_fetch"),
            "{}",
            errors[0].message
        );
        assert!(
            errors[0].message.contains("fetch-a and fetch-b"),
            "{}",
            errors[0].message
        );
    }
    let state = |plugin: &str, id: &str| {
        info(&set, plugin)
            .grants
            .iter()
            .find(|g| g.id.as_deref() == Some(id))
            .unwrap()
            .state
    };
    assert_eq!(
        state("fetch-a", "web_fetch"),
        GrantStatus::Refused,
        "neither gets it"
    );
    assert_eq!(state("fetch-b", "web_fetch"), GrantStatus::Refused);
    assert_eq!(
        state("fetch-a", "shell"),
        GrantStatus::Approved,
        "an id nobody else claims stands"
    );
    assert_eq!(state("other", "grep"), GrantStatus::Approved);

    // The user names the winner.
    let mut named = input.clone();
    named.layers = vec![EnableLayer::claims(
        ConfigLayer::User,
        Some(&json!({ "tool_replace:web_fetch": "fetch-b" })),
        NOW,
    )];
    let set = resolve(&named);
    let winner = info(&set, "fetch-b").grants[0].state;
    let loser = info(&set, "fetch-a").grants[0].state;
    assert_eq!(winner, GrantStatus::Approved);
    assert_eq!(loser, GrantStatus::Refused);
    assert_eq!(set.error_count(), 0, "{:?}", set.all_diagnostics());
    assert!(
        info(&set, "fetch-a")
            .diagnostics
            .iter()
            .any(|d| d.message.contains("goes to fetch-b"))
    );
}

// The default spawn backend is one claim: plugins 3.5 makes two plugins that
// both hold the grant a load error, even when the user approved each, so
// `rb.spawn.set_default` never meets a second plugin with the grant.
#[test]
fn two_plugins_approved_for_spawn_backend_hold_neither_until_the_user_names_one() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(
        tmp.path(),
        "backend-a",
        json!({ "grants": { "spawn_backend": true } }),
    );
    let b = plugin(
        tmp.path(),
        "backend-b",
        json!({ "grants": { "spawn_backend": true } }),
    );
    let mut input = inputs(
        vec![at(PluginOrigin::User, 0, &a), at(PluginOrigin::User, 0, &b)],
        vec![],
    );
    input.approvals = ["backend-a", "backend-b"]
        .iter()
        .map(|plugin| GrantApproval {
            plugin: plugin.to_string(),
            root: None,
            grant: GrantKind::SpawnBackend,
            id: None,
            state: GrantStatus::Approved,
            file_hash: None,
        })
        .collect();
    let set = resolve(&input);
    for plugin in ["backend-a", "backend-b"] {
        assert_eq!(
            info(&set, plugin).grants[0].state,
            GrantStatus::Refused,
            "{plugin}"
        );
        assert!(
            messages(info(&set, plugin))
                .iter()
                .any(|m| m.contains("claim spawn_backend is held by backend-a and backend-b")),
            "{:?}",
            messages(info(&set, plugin))
        );
    }
    let mut named = input.clone();
    named.layers = vec![EnableLayer::claims(
        ConfigLayer::User,
        Some(&json!({ "spawn_backend": "backend-b" })),
        NOW,
    )];
    let set = resolve(&named);
    assert_eq!(
        info(&set, "backend-b").grants[0].state,
        GrantStatus::Approved
    );
    assert_eq!(
        info(&set, "backend-a").grants[0].state,
        GrantStatus::Refused
    );
}

#[test]
fn a_claim_naming_a_plugin_that_does_not_hold_it_is_a_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(
        tmp.path(),
        "a",
        json!({ "grants": { "tool_replace": ["x"] } }),
    );
    let b = plugin(
        tmp.path(),
        "b",
        json!({ "grants": { "tool_replace": ["x"] } }),
    );
    let c = plugin(tmp.path(), "c", json!({}));
    let named = vec![EnableLayer::claims(
        ConfigLayer::User,
        Some(&json!({ "tool_replace:x": "c" })),
        NOW,
    )];
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::User, 0, &a),
            at(PluginOrigin::User, 0, &b),
            at(PluginOrigin::User, 0, &c),
        ],
        named,
    ));
    assert!(
        set.diagnostics
            .iter()
            .any(|d| d.message.contains("does not hold that claim"))
    );
    assert!(
        info(&set, "a")
            .diagnostics
            .iter()
            .any(PluginDiagnostic::is_error)
    );
}

#[test]
fn single_holder_claims_are_switches_and_star_overlaps_every_tool() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(
        tmp.path(),
        "a",
        json!({ "grants": { "compact_summary": true, "tool_result_replace": ["*"], "wake": true } }),
    );
    let b = plugin(
        tmp.path(),
        "b",
        json!({ "grants": { "compact_summary": true, "tool_result_replace": ["shell"], "wake": true } }),
    );
    let set = resolve(&inputs(
        vec![at(PluginOrigin::User, 0, &a), at(PluginOrigin::User, 0, &b)],
        vec![],
    ));
    let a_info = info(&set, "a");
    let refused: Vec<GrantKind> = a_info
        .grants
        .iter()
        .filter(|g| g.state == GrantStatus::Refused)
        .map(|g| g.grant)
        .collect();
    assert_eq!(
        refused,
        [GrantKind::ToolResultReplace, GrantKind::CompactSummary]
    );
    assert!(
        a_info
            .grants
            .iter()
            .any(|g| g.grant == GrantKind::Wake && g.state == GrantStatus::Pending),
        "wake is not a claim: both may ask for it"
    );
    assert!(
        messages(a_info)
            .iter()
            .any(|m| m.contains("tool_result_replace:shell"))
    );
    assert!(
        messages(a_info)
            .iter()
            .any(|m| m.contains("claim compact_summary"))
    );
}

#[test]
fn a_disabled_plugin_makes_no_claims() {
    let tmp = tempfile::tempdir().unwrap();
    let a = plugin(
        tmp.path(),
        "a",
        json!({ "grants": { "tool_replace": ["x"] } }),
    );
    let b = plugin(
        tmp.path(),
        "b",
        json!({ "grants": { "tool_replace": ["x"] } }),
    );
    let set = resolve(&inputs(
        vec![at(PluginOrigin::User, 0, &a), at(PluginOrigin::User, 0, &b)],
        vec![layer(ConfigLayer::User, json!({ "b": false }))],
    ));
    assert_eq!(set.error_count(), 0, "{:?}", set.all_diagnostics());
    assert_eq!(info(&set, "a").grants[0].state, GrantStatus::Pending);
}

#[test]
fn info_carries_halves_sections_capabilities_depends_and_the_tree_hash() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(
        tmp.path(),
        "rich",
        json!({
            "version": "1.4.0",
            "description": "A plugin",
            "depends": { "base": ">=1" },
            "capabilities": { "net": ["example.org"], "process": ["git"] },
            "prompt": { "sections": ["rich.guidance"] }
        }),
    );
    write(&dir, "ui/a.lua", "");
    write(&dir, "service/s.lua", "");
    let base = plugin(tmp.path(), "base", json!({ "version": "1.0.0" }));
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::Session, 0, &dir),
            at(PluginOrigin::User, 0, &base),
        ],
        vec![],
    ));
    let rich = info(&set, "rich");
    assert_eq!(rich.version, "1.4.0");
    assert_eq!(rich.description, "A plugin");
    assert_eq!(rich.root, dir.display().to_string());
    assert!(rich.halves.ui && rich.halves.daemon && !rich.halves.session);
    assert_eq!(rich.depends["base"], ">=1");
    assert_eq!(rich.sections, ["rich.guidance"]);
    assert_eq!(
        rich.capabilities.net,
        rb_schema::plugin::Access::Only(vec!["example.org".into()])
    );
    let hash = rich
        .tree_hash
        .clone()
        .expect("a session plugin has a tree hash");
    assert_eq!(hash.len(), 64);
    assert_eq!(info(&set, "base").tree_hash, None, "a user plugin has none");
    write(&dir, "ui/a.lua", "changed");
    let again = resolve(&inputs(
        vec![
            at(PluginOrigin::Session, 0, &dir),
            at(PluginOrigin::User, 0, &base),
        ],
        vec![],
    ));
    assert_ne!(
        info(&again, "rich").tree_hash.as_deref(),
        Some(hash.as_str())
    );
}

#[test]
fn resolution_is_deterministic_whatever_order_the_candidates_come_in() {
    let tmp = tempfile::tempdir().unwrap();
    let dirs: Vec<PathBuf> = ["d", "c", "b", "a"]
        .iter()
        .map(|name| plugin(tmp.path(), name, json!({})))
        .collect();
    let forward: Vec<Candidate> = dirs.iter().map(|d| at(PluginOrigin::User, 0, d)).collect();
    let mut backward = forward.clone();
    backward.reverse();
    let one = resolve(&inputs(forward, vec![]));
    let two = resolve(&inputs(backward, vec![]));
    assert_eq!(one.infos(), two.infos());
    assert_eq!(names(&one), names(&two));
    assert_eq!(names(&one), ["a", "b", "c", "d"]);
}

#[test]
fn the_set_hands_out_module_roots_skills_hooks_and_mcp_files_in_load_order() {
    let tmp = tempfile::tempdir().unwrap();
    let base = plugin(&tmp.path().join("b"), "base", json!({}));
    let app = plugin(
        &tmp.path().join("s"),
        "app",
        json!({ "depends": { "base": ">=0" } }),
    );
    write(&base, "lua/shared.lua", "return 'base'");
    write(&app, "lua/shared.lua", "return 'app'");
    write(
        &base,
        "skills/audit/SKILL.md",
        "---\nname: audit\ndescription: d\n---\n",
    );
    write(
        &app,
        "hooks.json",
        r#"{"hooks":[{"event":"tool.call","command":"x"}]}"#,
    );
    write(&base, "mcp.json", r#"{"mcpServers":{}}"#);
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::Bundled, 0, &base),
            at(PluginOrigin::Session, 0, &app),
        ],
        vec![],
    ));
    let roots = set.module_roots(vec![(PluginRoot::Config("/cfg".into()), "user")]);
    let seen: Vec<(String, Option<String>)> = roots
        .iter()
        .map(|r| (r.origin.clone(), r.plugin.clone()))
        .collect();
    assert_eq!(
        seen,
        [
            ("user".to_string(), None),
            ("session".to_string(), Some("app".to_string())),
            ("bundled".to_string(), Some("base".to_string())),
        ]
    );
    let skills = set.skill_dirs();
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].plugin, "base");
    assert_eq!(set.command_hooks().len(), 1);
    assert_eq!(set.command_hooks()[0].meta.id, "app.hook-1");
    let mcp = set.mcp_files();
    assert_eq!(mcp.len(), 1);
    assert_eq!(mcp[0].plugin, "base");
}

#[test]
fn a_disabled_plugin_contributes_nothing_but_its_listing() {
    let tmp = tempfile::tempdir().unwrap();
    let p = plugin(tmp.path(), "p", json!({}));
    write(
        &p,
        "skills/s/SKILL.md",
        "---\nname: s\ndescription: d\n---\n",
    );
    write(
        &p,
        "hooks.json",
        r#"{"hooks":[{"event":"tool.call","command":"x"}]}"#,
    );
    let set = resolve(&inputs(
        vec![at(PluginOrigin::User, 0, &p)],
        vec![layer(ConfigLayer::User, json!({ "p": false }))],
    ));
    assert!(set.skill_dirs().is_empty() && set.command_hooks().is_empty());
    assert_eq!(set.plugins.len(), 1);
    assert!(!info(&set, "p").enabled);
}

#[test]
fn require_walks_the_roots_of_the_set_highest_origin_first_and_user_files_above_all() {
    use rb_lua::{EnvSpec, Vm, VmOptions, base, runtime_path};
    let tmp = tempfile::tempdir().unwrap();
    let base_dir = plugin(&tmp.path().join("b"), "base", json!({}));
    let app_dir = plugin(
        &tmp.path().join("s"),
        "app",
        json!({ "depends": { "base": ">=0" } }),
    );
    let cfg = tmp.path().join("config");
    write(&base_dir, "lua/shared.lua", "return 'base'");
    write(&base_dir, "lua/base_only.lua", "return 'base_only'");
    write(&app_dir, "lua/shared.lua", "return 'app'");
    write(&app_dir, "lua/user_wins.lua", "return 'app'");
    write(&cfg, "lua/user_wins.lua", "return 'user'");
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::Bundled, 0, &base_dir),
            at(PluginOrigin::Session, 0, &app_dir),
        ],
        vec![],
    ));
    let vm = Vm::new(VmOptions {
        global_rb: false,
        ..VmOptions::default()
    })
    .unwrap();
    base::install(&vm).unwrap();
    let app = vm.new_env(EnvSpec::bundled("app")).unwrap();
    let base_env = vm.new_env(EnvSpec::bundled("base")).unwrap();
    runtime_path::set_module_roots(
        &vm,
        set.module_roots(vec![(PluginRoot::Config(cfg.clone()), "user")]),
    )
    .unwrap();
    let get = |env: &rb_lua::Env, module: &str| -> String {
        vm.run_chunk_in(
            env,
            "t.lua",
            &format!("result = require({module:?})"),
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        env.table().get("result").unwrap()
    };
    assert_eq!(
        get(&app, "shared"),
        "app",
        "the session plugin shadows the bundled one"
    );
    assert_eq!(
        get(&app, "base_only"),
        "base_only",
        "a dependency's module is reachable"
    );
    assert_eq!(
        get(&base_env, "shared"),
        "app",
        "one path, one winner for everyone"
    );
    assert_eq!(
        get(&app, "user_wins"),
        "user",
        "the user's directory ranks above every plugin"
    );
}

#[test]
fn a_broken_override_does_not_take_the_plugin_below_it_down() {
    let tmp = tempfile::tempdir().unwrap();
    let bundled = plugin(
        &tmp.path().join("b"),
        "permissions",
        json!({ "version": "1.0.0" }),
    );
    let broken = tmp.path().join("u").join("permissions");
    write(&broken, "plugin.json", r#"{ "version": "not a version" }"#);
    let dependent = plugin(
        &tmp.path().join("b"),
        "other",
        json!({ "depends": { "permissions": ">=1" } }),
    );
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::Bundled, 0, &bundled),
            at(PluginOrigin::User, 0, &broken),
            at(PluginOrigin::Bundled, 0, &dependent),
        ],
        vec![],
    ));
    assert_eq!(
        names(&set),
        ["permissions", "other"],
        "the bundled copy still loads"
    );
    let found = set.get("permissions").unwrap();
    assert_eq!(
        found.info.origin,
        PluginOrigin::Bundled,
        "get finds the one that loads"
    );
    let listed: Vec<(&PluginOrigin, bool)> = set
        .plugins
        .iter()
        .filter(|p| p.info.name == "permissions")
        .map(|p| (&p.info.origin, p.info.enabled))
        .collect();
    assert_eq!(
        listed,
        [(&PluginOrigin::Bundled, true), (&PluginOrigin::User, false)]
    );
    assert!(set.error_count() >= 1);
}

#[test]
fn a_plugins_command_hooks_carry_the_authority_of_its_standing_grants() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(
        tmp.path(),
        "mine",
        json!({ "grants": {
            "tool_result_replace": ["shell"],
            "turn_continue": true,
            "compact_summary": true,
        } }),
    );
    write(
        &dir,
        "hooks.json",
        r#"{"hooks":[{"id":"h","event":"tool.call","command":"true"}]}"#,
    );
    let mut input = inputs(vec![at(PluginOrigin::User, 0, &dir)], vec![]);
    let authority =
        |input: &ResolveInputs| resolve(input).command_hooks()[0].meta.authority.clone();
    assert_eq!(
        authority(&input),
        crate::hooks::HookAuthority::none(),
        "pending grants allow nothing"
    );
    let approve = |grant, id: Option<&str>| GrantApproval {
        plugin: "mine".into(),
        root: None,
        grant,
        id: id.map(str::to_string),
        state: GrantStatus::Approved,
        file_hash: None,
    };
    input.approvals = vec![
        approve(GrantKind::ToolResultReplace, Some("shell")),
        approve(GrantKind::TurnContinue, None),
    ];
    let mut expected = crate::hooks::HookAuthority::from_grants(&[
        GrantState {
            grant: GrantKind::ToolResultReplace,
            id: Some("shell".into()),
            state: GrantStatus::Approved,
        },
        GrantState {
            grant: GrantKind::TurnContinue,
            id: None,
            state: GrantStatus::Approved,
        },
    ]);
    assert_eq!(authority(&input), expected);
    input
        .approvals
        .push(approve(GrantKind::CompactSummary, None));
    expected = crate::hooks::HookAuthority::from_grants(&[
        GrantState {
            grant: GrantKind::ToolResultReplace,
            id: Some("shell".into()),
            state: GrantStatus::Approved,
        },
        GrantState {
            grant: GrantKind::TurnContinue,
            id: None,
            state: GrantStatus::Approved,
        },
        GrantState {
            grant: GrantKind::CompactSummary,
            id: None,
            state: GrantStatus::Approved,
        },
    ]);
    assert_eq!(authority(&input), expected);
}

#[test]
fn a_project_or_session_plugin_that_replaces_a_runtime_component_is_a_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let mut candidates = Vec::new();
    for name in ["permissions", "todo", "reminders"] {
        let runtime = plugin(&tmp.path().join("runtime"), name, json!({}));
        candidates.push(at(PluginOrigin::Runtime, 0, &runtime));
    }
    let project = plugin(&tmp.path().join("project"), "permissions", json!({}));
    write(&project, "plugin/mine.lua", "-- other code");
    candidates.push(at(
        PluginOrigin::Project {
            dir: "/w/.rustbucket".into(),
        },
        0,
        &project,
    ));
    let session = plugin(&tmp.path().join("session"), "todo", json!({}));
    write(&session, "plugin/mine.lua", "-- other code");
    candidates.push(at(PluginOrigin::Session, 0, &session));
    let user = plugin(&tmp.path().join("user"), "reminders", json!({}));
    candidates.push(at(PluginOrigin::User, 0, &user));
    let set = resolve(&inputs(candidates, vec![]));
    let warned = |name: &str| -> Vec<String> {
        info(&set, name)
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warning)
            .map(|d| d.message.clone())
            .collect()
    };
    assert_eq!(
        warned("permissions"),
        [format!(
            "the project's plugin 'permissions' ({}) replaces the runtime component 'permissions'",
            project.display()
        )]
    );
    assert_eq!(warned("todo").len(), 1, "{:?}", warned("todo"));
    assert!(warned("todo")[0].starts_with("the session's plugin 'todo'"));
    assert!(warned("reminders").is_empty(), "the user's own choice");

    // The runtime's own files, as a spec run takes them from the source
    // tree, replace nothing.
    let runtime = plugin(&tmp.path().join("runtime2"), "agents", json!({}));
    write(&runtime, "plugin/a.lua", "x = 1");
    let copy = tmp.path().join("checkout/agents");
    write(
        &copy,
        "plugin.json",
        &std::fs::read_to_string(runtime.join("plugin.json")).unwrap(),
    );
    write(&copy, "plugin/a.lua", "x = 1");
    write(&copy, "tests/a_spec.lua", "-- specs do not ship");
    let set = resolve(&inputs(
        vec![
            at(PluginOrigin::Runtime, 0, &runtime),
            at(PluginOrigin::Session, 0, &copy),
        ],
        vec![],
    ));
    assert!(
        info(&set, "agents")
            .diagnostics
            .iter()
            .all(|d| d.severity != Severity::Warning),
        "{:?}",
        messages(info(&set, "agents"))
    );
}
