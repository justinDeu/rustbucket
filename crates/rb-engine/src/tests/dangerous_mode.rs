//! The launch-only `dangerous` mode: which sessions have it, how it is
//! unlocked and what keeps the unlock.

use super::mode_persistence::opened_mode;
use super::*;

const DANGEROUS: &str = "dangerous";

async fn engine_with(dir: &TestDir, init: &str) -> Arc<Engine> {
    let config = crate::testing::fake_config_in(dir, &["anthropic"]);
    std::fs::write(
        config.paths.init_lua_path(),
        format!("rb.providers.register('anthropic')\n{init}"),
    )
    .unwrap();
    Arc::new(build_engine(config).unwrap())
}

async fn open(
    app: &Arc<Engine>,
    cwd: &str,
    resume: Option<&str>,
    dangerous: bool,
) -> Vec<ServerEvent> {
    app.open_session_with(
        resume.map(str::to_string),
        "anthropic".into(),
        "claude-sonnet-4-5".into(),
        cwd.into(),
        OpenOptions {
            dangerous,
            ..OpenOptions::default()
        },
    )
    .await
    .unwrap()
}

async fn mode_names(app: &Arc<Engine>, id: &str) -> Vec<String> {
    app.list_permission_modes(id)
        .await
        .unwrap()
        .modes
        .into_iter()
        .map(|mode| mode.name)
        .collect()
}

/// Keep `id` on disk with a message, so a later open resumes a session that
/// has a history.
async fn keep(app: &Arc<Engine>, id: &str) {
    let handle = app.get_session(id).await.unwrap();
    let mut record = handle.lock().await;
    record.messages.push(TranscriptMessage::user_text("hello"));
    app.log.save(&record).await.unwrap();
}

fn refusal(error: &anyhow::Error) -> Option<rb_ipc::ErrorCode> {
    error.downcast_ref::<crate::Refusal>().map(|r| r.code)
}

#[tokio::test]
async fn a_session_nobody_unlocked_has_no_dangerous_mode() {
    let dir = TestDir::new();
    let app = engine_with(&dir, "").await;
    let cwd = dir.to_string_lossy().into_owned();
    let opened = open(&app, &cwd, None, false).await;
    let (id, mode) = opened_mode(&opened);
    assert_eq!(mode, "regular");
    // A startup request names the flag whether or not the mode is there.
    let error = app
        .set_run_options(id, None, None, None, None, Some(DANGEROUS.into()), false)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("--dangerous"), "{error}");
    let names = mode_names(&app, id).await;
    assert!(!names.iter().any(|name| name == DANGEROUS), "{names:?}");
    assert!(names.iter().any(|name| name == "auto"), "{names:?}");

    let error = app
        .set_permission_mode(id, DANGEROUS.into())
        .await
        .unwrap_err();
    assert_eq!(
        refusal(&error),
        Some(rb_ipc::ErrorCode::UnknownPermissionMode)
    );
}

#[tokio::test]
async fn the_launch_flag_starts_the_session_in_dangerous_and_the_unlock_outlives_a_reload() {
    let dir = TestDir::new();
    let app = engine_with(&dir, "").await;
    let cwd = dir.to_string_lossy().into_owned();
    let opened = open(&app, &cwd, None, true).await;
    let (id, mode) = opened_mode(&opened);
    let id = id.to_string();
    assert_eq!(mode, DANGEROUS);
    assert!(mode_names(&app, &id).await.contains(&DANGEROUS.to_string()));
    assert_eq!(app.status_snapshot(&id).await.unwrap().mode, DANGEROUS);

    // A reload builds the runtime again, and the unlock is on the session.
    app.reload_permissions(&id).await.unwrap();
    let runtime = app.get_runtime(&id).await.unwrap();
    assert_eq!(runtime.current_mode().await, DANGEROUS);
    assert!(runtime.engine.has_mode(DANGEROUS));
    assert!(runtime.plugins.run.dangerous);

    // A child agent's runtime has the unlock and the mode.
    let child = runtime.child(DANGEROUS.into());
    assert!(child.plugins.run.dangerous);
    assert!(child.engine.has_mode(DANGEROUS));
    assert_eq!(child.current_mode().await, DANGEROUS);

    // Once unlocked, the user may switch away and back.
    app.set_permission_mode(&id, "plan".into()).await.unwrap();
    app.set_permission_mode(&id, DANGEROUS.into())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_startup_request_for_a_launch_only_mode_is_refused_even_when_it_is_unlocked() {
    let dir = TestDir::new();
    let app = engine_with(&dir, "").await;
    let cwd = dir.to_string_lossy().into_owned();
    let opened = open(&app, &cwd, None, true).await;
    let id = opened_mode(&opened).0.to_string();
    let error = app
        .set_run_options(&id, None, None, None, None, Some(DANGEROUS.into()), false)
        .await
        .unwrap_err();
    assert_eq!(
        refusal(&error),
        Some(rb_ipc::ErrorCode::UnknownPermissionMode)
    );
    assert!(error.to_string().contains("--dangerous"), "{error}");

    // The same request for another mode goes through.
    app.set_run_options(&id, None, None, None, None, Some("plan".into()), false)
        .await
        .unwrap();
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "plan"
    );
}

#[tokio::test]
async fn a_saved_dangerous_session_resumes_in_the_default_mode_unless_the_launch_unlocks_it() {
    let dir = TestDir::new();
    let app = engine_with(&dir, "").await;
    let cwd = dir.to_string_lossy().into_owned();
    let opened = open(&app, &cwd, None, true).await;
    let id = opened_mode(&opened).0.to_string();
    keep(&app, &id).await;
    assert_eq!(
        app.store
            .load(&id)
            .await
            .unwrap()
            .permission_mode
            .as_deref(),
        Some(DANGEROUS)
    );

    // Without the unlock the mode is gone: the session runs in the default
    // mode and says why, and the record still holds `dangerous`.
    let resumed = open(&app, &cwd, Some(&id), false).await;
    assert_eq!(opened_mode(&resumed).1, "regular");
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(!runtime.engine.has_mode(DANGEROUS));
    assert_eq!(
        runtime.lost_mode.lock().unwrap().as_deref(),
        Some(DANGEROUS)
    );
    assert!(
        runtime
            .config_errors
            .iter()
            .any(|error| error.message.contains(DANGEROUS)),
        "{:?}",
        runtime.config_errors
    );
    assert_eq!(
        app.store.saved_mode(&id).await.unwrap().as_deref(),
        Some(DANGEROUS)
    );

    // With the flag it comes back.
    let resumed = open(&app, &cwd, Some(&id), true).await;
    assert_eq!(opened_mode(&resumed).1, DANGEROUS);
    let runtime = app.get_runtime(&id).await.unwrap();
    assert_eq!(runtime.current_mode().await, DANGEROUS);
    assert!(runtime.lost_mode.lock().unwrap().is_none());
}

#[tokio::test]
async fn the_flag_replaces_the_saved_mode_of_a_resumed_session() {
    let dir = TestDir::new();
    let app = engine_with(&dir, "").await;
    let cwd = dir.to_string_lossy().into_owned();
    let opened = open(&app, &cwd, None, false).await;
    let id = opened_mode(&opened).0.to_string();
    app.set_permission_mode(&id, "plan".into()).await.unwrap();
    keep(&app, &id).await;

    let resumed = open(&app, &cwd, Some(&id), true).await;
    assert_eq!(opened_mode(&resumed).1, DANGEROUS);
    assert_eq!(
        app.store.saved_mode(&id).await.unwrap().as_deref(),
        Some(DANGEROUS)
    );
}

#[tokio::test]
async fn the_users_default_mode_unlocks_it_and_a_reload_reapplies_that() {
    let dir = TestDir::new();
    let app = engine_with(&dir, "rb.opt.permissions = { default_mode = 'dangerous' }").await;
    let cwd = dir.to_string_lossy().into_owned();
    let opened = open(&app, &cwd, None, false).await;
    let (id, mode) = opened_mode(&opened);
    let id = id.to_string();
    assert_eq!(mode, DANGEROUS);
    assert!(mode_names(&app, &id).await.contains(&DANGEROUS.to_string()));

    app.reload_permissions(&id).await.unwrap();
    let runtime = app.get_runtime(&id).await.unwrap();
    assert_eq!(runtime.current_mode().await, DANGEROUS);
    assert!(runtime.engine.has_mode(DANGEROUS));
    assert!(
        runtime.config_errors.is_empty(),
        "{:?}",
        runtime.config_errors
    );
    assert!(runtime.child(DANGEROUS.into()).engine.has_mode(DANGEROUS));

    // Take the line out of the config and the next reload drops the mode, as
    // it does for any mode its config stops registering.
    std::fs::write(
        app.paths.init_lua_path(),
        "rb.providers.register('anthropic')",
    )
    .unwrap();
    app.reload_permissions(&id).await.unwrap();
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(!runtime.engine.has_mode(DANGEROUS));
    assert_eq!(runtime.current_mode().await, "regular");
}

#[tokio::test]
async fn a_launch_only_mode_of_the_users_own_is_kept_out_of_a_locked_session() {
    let dir = TestDir::new();
    let app = engine_with(
        &dir,
        "rb.permissions.register_mode('careful', { default = 'ask', launch_only = true, rules = {} })",
    )
    .await;
    let cwd = dir.to_string_lossy().into_owned();
    let opened = open(&app, &cwd, None, false).await;
    let id = opened_mode(&opened).0.to_string();
    assert!(!mode_names(&app, &id).await.contains(&"careful".to_string()));
    let opened = open(&app, &cwd, None, true).await;
    let id = opened_mode(&opened).0.to_string();
    assert!(mode_names(&app, &id).await.contains(&"careful".to_string()));
}

/// The environment a shell call inherits follows the mode's `inherit_env`
/// property, not its name: a login shell is kept where the daemon's
/// environment is, and a plain `sh -c` where the allowlist applies.
#[tokio::test]
async fn the_shell_environment_follows_the_modes_inherit_env_property() {
    let dir = TestDir::new();
    let init = dir.join("init.lua");
    std::fs::write(
        &init,
        "rb.permissions.register_mode('careful', { default = 'ask', rules = {} })\n\
         rb.permissions.register_mode('trusting', { default = 'ask', inherit_env = true, rules = {} })",
    )
    .unwrap();
    let app = Arc::new(build_engine(fake_config()).unwrap());
    let runtime = SessionRuntime::new_unlocked(&init, None).unwrap();
    for (mode, inherits) in [
        ("regular", true),
        (DANGEROUS, true),
        ("trusting", true),
        ("plan", false),
        ("auto", false),
        ("careful", false),
    ] {
        runtime.set_mode(mode.into()).await;
        let exec = app.session_exec(&runtime).await;
        let spec = exec
            .wrap(rb_tools::exec::shell_spec(
                "true",
                std::path::Path::new("/"),
            ))
            .unwrap();
        let login = spec.args.first().is_some_and(|arg| arg == "-lc");
        assert_eq!(login, inherits, "{mode}");
    }
}

#[tokio::test]
async fn an_agents_startup_mode_cannot_start_a_launch_only_mode_the_config_unlocked() {
    let dir = TestDir::new();
    let app = engine_with(
        &dir,
        "rb.opt.permissions = { default_mode = 'dangerous' }\n\
         rb.agents.patch('explore', { permission = { mode = 'dangerous' } })",
    )
    .await;
    let cwd = dir.to_string_lossy().into_owned();

    // Unlocked by the config only: the agent's mode is refused.
    let opened = open(&app, &cwd, None, false).await;
    let id = opened_mode(&opened).0.to_string();
    let error = app
        .set_run_options(&id, None, None, None, Some("explore".into()), None, false)
        .await
        .unwrap_err();
    assert_eq!(
        refusal(&error),
        Some(rb_ipc::ErrorCode::UnknownPermissionMode)
    );
    assert!(error.to_string().contains("--dangerous"), "{error}");

    // The launch that carries the flag keeps `dangerous`, the agent
    // notwithstanding.
    let opened = open(&app, &cwd, None, true).await;
    let id = opened_mode(&opened).0.to_string();
    app.set_run_options(&id, None, None, None, Some("explore".into()), None, false)
        .await
        .unwrap();
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        DANGEROUS
    );
}
