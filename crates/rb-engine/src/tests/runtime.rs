//! `SessionRuntime`: building one, and isolating a broken config.

use super::*;

/// A session with no permission mode registered opens in the built-in mode
/// that asks before every action, and the set says why as an error.
#[tokio::test]
async fn a_session_with_no_mode_opens_in_the_fallback_that_asks_before_everything() {
    use rb_tools::permissions::PermissionEffect;
    use rb_tools::permissions::registry::FALLBACK_MODE;
    for (init, after, cause) in [
        // The component is off.
        (
            "rb.opt.permissions.enabled = false",
            "",
            "the permissions component is off (disabled by rb.opt.permissions.enabled)",
        ),
        // It loaded, and the user's after/init.lua took every mode away.
        (
            "",
            "rb.permissions.clear_modes()",
            "registered no mode 'regular'",
        ),
    ] {
        let tmp = TestDir::new();
        let path = tmp.join("init.lua");
        std::fs::write(&path, init).expect("write");
        std::fs::create_dir_all(tmp.join("after")).expect("after dir");
        std::fs::write(tmp.join("after/init.lua"), after).expect("write");

        let runtime = SessionRuntime::new(&path, None).expect("the session opens");
        assert_eq!(runtime.current_mode().await, FALLBACK_MODE);
        let registry = runtime.host.registry();
        let mode = registry
            .lock()
            .unwrap()
            .mode(FALLBACK_MODE)
            .unwrap()
            .clone();
        assert_eq!(mode.default_effect, PermissionEffect::Ask);
        assert!(mode.rule_ids.is_empty());
        assert!(!mode.standing_allows);
        let error = runtime
            .plugins
            .set
            .all_diagnostics()
            .into_iter()
            .find(|d| d.is_error() && d.message.contains("no permission mode is registered"))
            .unwrap_or_else(|| panic!("an error diagnostic for {init:?} {after:?}"))
            .clone();
        assert!(error.message.contains(cause), "{}", error.message);
        // todo_write declares `allow`; the fallback asks before it anyway.
        {
            let todo = runtime
                .host
                .tool_overlay()
                .add
                .into_iter()
                .find(|(name, _)| name == "todo_write")
                .expect("todo_write")
                .1;
            let scope = rb_tools::scope::ScopeRoots::new(tmp.as_ref(), &[], None);
            let input = serde_json::json!({ "todos": [] });
            let decision = rb_tools::ToolGate::check(
                runtime.engine.as_ref(),
                &rb_tools::GateCall {
                    name: "todo_write",
                    descriptor: todo.descriptor(),
                    input: &input,
                },
                &rb_tools::GateContext {
                    session_id: "s",
                    mode: FALLBACK_MODE,
                    cwd: tmp.as_ref(),
                    scope: &scope,
                },
            )
            .await
            .expect("check");
            assert!(
                matches!(decision, rb_tools::GateDecision::Ask(_)),
                "{decision:?}"
            );
        }
    }
}

#[tokio::test]
async fn session_runtime_configures_default_permission_mode() {
    let tmp = TestDir::new();
    let init = tmp.join("init.lua");
    let regular = SessionRuntime::new(&init, None).unwrap();
    assert_eq!(regular.current_mode().await, "regular");
    // `auto` runs once its reviewer is named.
    std::fs::write(
        &init,
        "default_permission_mode = 'auto'\nrb.opt.permissions = {modes={auto={reviewer={provider='p', model='m'}}}}",
    )
    .unwrap();
    let auto = SessionRuntime::new(&init, None).unwrap();
    assert_eq!(auto.current_mode().await, "auto");
    assert_eq!(auto.child(auto.mode_now()).current_mode().await, "auto");
    assert_eq!(auto.child("plan".into()).current_mode().await, "plan");
    let project_init = tmp.join("project.lua");
    std::fs::write(&project_init, "default_permission_mode = 'plan'").unwrap();
    let project = SessionRuntime::new(
        &init,
        Some(crate::plugins::ProjectInit {
            path: project_init.clone(),
            source: std::fs::read_to_string(project_init).unwrap(),
            approved: Default::default(),
        }),
    )
    .unwrap();
    assert_eq!(project.current_mode().await, "plan");
    auto.set_mode("dangerous".into()).await;
    assert_eq!(auto.current_mode().await, "dangerous");
    std::fs::write(&init, "default_permission_mode = 'plan'; rb.opt.permissions = {default_mode='auto', modes={auto={reviewer={provider='p', model='m'}}}}; default_permission_mode = 'dangerous'").unwrap();
    let nested = SessionRuntime::new(&init, None).unwrap();
    assert_eq!(nested.current_mode().await, "auto");
    std::fs::write(
        &init,
        "rb.opt.permissions = {modes={auto={reviewer={model='reload-reviewer'}}}}",
    )
    .unwrap();
    let rebuilt = SessionRuntime::new(&init, None).unwrap();
    assert_eq!(rebuilt.current_mode().await, "regular");
    assert_eq!(
        rebuilt
            .engine
            .auto_review_config("auto")
            .unwrap()
            .model
            .as_deref(),
        Some("reload-reviewer")
    );
    std::fs::write(&init, "default_permission_mode = 'missing'").unwrap();
    // A default that names no registered mode opens in `regular`, with an
    // error that names the mode.
    let missing = SessionRuntime::new(&init, None).expect("a config never stops an open");
    assert_eq!(missing.current_mode().await, "regular");
    assert!(
        missing
            .config_errors
            .iter()
            .any(|e| e.message.contains("'missing'")),
        "{:?}",
        missing.config_errors
    );
}

/// A broken *global* init.lua must not abort session boot. The session comes
/// up on the bundled plugins' defaults, and the failure is recorded (with its
/// path) in `config_errors` so the daemon can surface it. Issue #63.
#[tokio::test]
async fn session_runtime_new_isolates_broken_global_init() {
    let tmp = TestDir::new();
    let init = tmp.join("init.lua");
    // Not valid Lua: `load_user_init` returns Err rather than propagating.
    std::fs::write(&init, "this is not valid lua !!!").expect("write");

    let rt = SessionRuntime::new(&init, None).expect("broken global init must not abort boot");

    // Built-in defaults survive a broken user init (the bundled plugins load first).
    assert!(
        rt.engine.has_mode("regular"),
        "a bundled default mode must survive a broken user init"
    );
    assert!(
        rt.engine.has_mode("auto"),
        "the opt-in auto mode is bundled"
    );
    // The failure is recorded, naming the offending path.
    assert_eq!(
        rt.config_errors.len(),
        1,
        "the one broken file must be recorded"
    );
    assert_eq!(rt.config_errors[0].path, init.to_string_lossy());
    assert!(
        !rt.config_errors[0].message.is_empty(),
        "the eval error must be captured"
    );
    // A file that failed to load must not appear as successfully loaded.
    assert!(
        rt.loaded_config_paths.is_empty(),
        "a failed file must not be reported in loaded_config_paths"
    );
}

/// A broken *project* `.rustbucket/init.lua` with a valid global must still apply the
/// global config and boot; the project failure alone is recorded. Issue #63.
#[tokio::test]
async fn session_runtime_new_isolates_broken_project_init() {
    let tmp = TestDir::new();

    // Valid global init that defines a custom mode we can observe.
    let global = tmp.join("init.lua");
    std::fs::write(
        &global,
        r#"rb.permissions.register_mode("bb63mode", { label = "T", description = "d", default = "allow", rules = {} })"#,
    )
    .expect("write global");

    // A project checkout with a broken `.rustbucket/init.lua`.
    let project = tmp.join("project");
    std::fs::create_dir_all(project.join(".rustbucket")).expect("project .rustbucket");
    let project_init = project.join(".rustbucket").join("init.lua");
    std::fs::write(&project_init, "this is not valid lua !!!").expect("write project");

    let trusted = crate::plugins::ProjectInit {
        path: project_init.clone(),
        source: std::fs::read_to_string(&project_init).expect("read project"),
        approved: Default::default(),
    };
    let rt = SessionRuntime::new(&global, Some(trusted))
        .expect("broken project init must not abort boot");

    // The valid global config took effect.
    assert!(
        rt.engine.has_mode("bb63mode"),
        "global init.lua must apply even when the project init is broken"
    );
    // Only the project file is recorded as failed.
    assert_eq!(
        rt.config_errors.len(),
        1,
        "only the broken project file must be recorded"
    );
    assert_eq!(rt.config_errors[0].path, project_init.to_string_lossy());
    // The clean global appears in loaded paths; the broken project does not.
    assert_eq!(
        rt.loaded_config_paths,
        vec![global.to_string_lossy().to_string()],
        "only the cleanly-loaded global should be listed as loaded"
    );
}

/// A project `init.lua` the user has not trusted does not run, and its `.rustbucket`
/// directory is no require root, so neither can reach the standard library.
#[tokio::test]
async fn an_untrusted_project_init_does_not_run() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let global = tmp.path().join("config/init.lua");
    std::fs::create_dir_all(tmp.path().join("config/after")).expect("config dir");
    std::fs::write(&global, "").expect("write global");
    // The user's init.lua runs before the project's, so it is the after file
    // that would see a project module.
    std::fs::write(
        tmp.path().join("config/after/init.lua"),
        "ok, planted = pcall(require, 'planted')\nplanted_loaded = ok and planted or false",
    )
    .expect("write global after");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".git")).expect("git marker");
    std::fs::create_dir_all(project.join(".rustbucket")).expect("project .rustbucket");
    let marker = tmp.path().join("ran");
    std::fs::write(
        project.join(".rustbucket/init.lua"),
        format!("io.open({:?}, 'w'):close()", marker.to_string_lossy()),
    )
    .expect("write project init");
    std::fs::write(project.join(".rustbucket/planted.lua"), "return true").expect("planted module");

    let store = crate::config::trust::TrustStore::at(tmp.path().join("data/state.json"));
    let untrusted = crate::plugins::WorkspaceTrust::assess(&project, &store, false, &[], &[]);
    assert_eq!(untrusted.state(), crate::plugins::TrustState::Untrusted);
    let rt = SessionRuntime::new(&global, untrusted.project_init()).expect("runtime");

    assert!(!marker.exists(), "the untrusted project init ran");
    assert_eq!(
        rt.host.global_string("planted_loaded"),
        None,
        "a module under an untrusted .rustbucket must not be require-able"
    );
    assert!(
        !rt.host
            .lua()
            .globals()
            .get::<bool>("planted_loaded")
            .unwrap()
    );
    assert!(rt.config_errors.is_empty(), "{:?}", rt.config_errors);

    untrusted
        .record(&store, "2026-10-05T12:00:00.000Z")
        .expect("trust");
    let trusted = crate::plugins::WorkspaceTrust::assess(&project, &store, false, &[], &[]);
    let rt = SessionRuntime::new(&global, trusted.project_init()).expect("runtime");
    assert!(marker.exists(), "the trusted project init did not run");
    assert!(
        rt.host
            .lua()
            .globals()
            .get::<bool>("planted_loaded")
            .unwrap()
    );
}

/// The session loader also runs `.rustbucket/after/init.lua` of a project. It runs
/// on the same footing as `.rustbucket/init.lua`: never for an untrusted project, and
/// the project's `init.lua` runs from the text the trust check hashed.
#[tokio::test]
async fn an_untrusted_project_after_init_does_not_run() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let global = tmp.path().join("config/init.lua");
    std::fs::create_dir_all(global.parent().unwrap()).expect("config dir");
    std::fs::write(&global, "").expect("write global");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".git")).expect("git marker");
    std::fs::create_dir_all(project.join(".rustbucket/after")).expect("project .rustbucket/after");
    std::fs::write(project.join(".rustbucket/init.lua"), "init_ran = true").expect("write init");
    let marker = tmp.path().join("after-ran");
    std::fs::write(
        project.join(".rustbucket/after/init.lua"),
        format!("io.open({:?}, 'w'):close()", marker.to_string_lossy()),
    )
    .expect("write after");

    let store = crate::config::trust::TrustStore::at(tmp.path().join("data/state.json"));
    let assess = || crate::plugins::WorkspaceTrust::assess(&project, &store, false, &[], &[]);
    let rt = SessionRuntime::new(&global, assess().project_init()).expect("runtime");
    assert!(
        !marker.exists(),
        "the untrusted project's after/init.lua ran"
    );
    assert_eq!(
        rt.loaded_config_paths,
        [global.to_string_lossy().to_string()],
        "only the global init loaded"
    );

    assess()
        .record(&store, "2026-10-05T12:00:00.000Z")
        .expect("trust");
    let rt = SessionRuntime::new(&global, assess().project_init()).expect("runtime");
    assert!(
        marker.exists(),
        "the trusted project's after/init.lua did not run"
    );
    assert!(
        rt.loaded_config_paths
            .iter()
            .any(|path| path.ends_with(".rustbucket/after/init.lua")),
        "{:?}",
        rt.loaded_config_paths
    );

    // An edit to the after file asks again, and then nothing of the project runs.
    std::fs::remove_file(&marker).expect("clear marker");
    std::fs::write(
        project.join(".rustbucket/after/init.lua"),
        format!(
            "io.open({:?}, 'w'):close()\n-- edited",
            marker.to_string_lossy()
        ),
    )
    .expect("edit after");
    let edited = assess();
    assert_eq!(edited.state(), crate::plugins::TrustState::Changed);
    let rt = SessionRuntime::new(&global, edited.project_init()).expect("runtime");
    assert!(
        !marker.exists(),
        "an edited after/init.lua ran without trust"
    );
    assert_eq!(
        rt.loaded_config_paths,
        [global.to_string_lossy().to_string()],
        "nothing of the project loaded"
    );
}

/// A fully valid config records no errors. Issue #63.
#[tokio::test]
async fn session_runtime_new_records_no_errors_on_valid_config() {
    let tmp = TestDir::new();
    let global = tmp.join("init.lua");
    std::fs::write(
        &global,
        r#"rb.permissions.register_mode("bb63ok", { label = "T", description = "d", default = "allow", rules = {} })"#,
    )
    .expect("write");

    let rt = SessionRuntime::new(&global, None).expect("valid config must build");

    assert!(
        rt.config_errors.is_empty(),
        "a valid config must record no errors, got: {:?}",
        rt.config_errors
    );
    assert_eq!(
        rt.loaded_config_paths,
        vec![global.to_string_lossy().to_string()],
        "the loaded global should be listed"
    );
}

/// Regression for issue #64: provider resolution must read from the session's
/// own Lua VM (which evaluated `init.lua` exactly once at construction) rather
/// than re-evaluating `init.lua` in a throwaway VM. The init.lua appends a
/// marker line every time its top level runs; after building the runtime *and*
/// reading its provider registry, the marker file must contain exactly one
/// line. Before the fix, a session-scoped provider build re-ran `init.lua` in a
/// separate VM, so the top-level side effect executed twice.
#[tokio::test]
async fn session_runtime_resolves_providers_from_own_vm_evaluated_once() {
    let tmp = TestDir::new();
    let marker = tmp.join("evals.log");
    let init = tmp.join("init.lua");
    // Top-level side effect: record each evaluation. Also register a custom
    // provider so we can assert the session VM's registry is what we read.
    std::fs::write(
        &init,
        format!(
            r#"
            local f = io.open({marker:?}, "a")
            f:write("eval\n")
            f:close()
            rb.providers.add({{
              name = "sidefx",
              kind = "openai-compat",
              base_url = "https://example.test/v1",
              api_key_env = "SIDEFX_API_KEY",
              default_model = "m-1",
              models = {{ "m-1" }},
            }})
        "#,
            marker = marker,
        ),
    )
    .expect("write init.lua");

    let runtime = SessionRuntime::new(&init, None).expect("SessionRuntime::new");

    // Resolve providers from the session VM. This must NOT re-evaluate init.lua.
    let providers = runtime.providers().expect("providers from session VM");
    assert!(
        providers.iter().any(|p| p.name == "sidefx"),
        "session VM registry should contain the init.lua-registered provider"
    );

    let evals = std::fs::read_to_string(&marker).expect("read marker");
    let count = evals.lines().filter(|l| !l.is_empty()).count();
    assert_eq!(
        count, 1,
        "init.lua top-level side effect must run exactly once (session VM only), got {count}"
    );
}
