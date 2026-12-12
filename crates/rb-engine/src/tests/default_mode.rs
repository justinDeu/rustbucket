//! `auto` is the default mode, and it runs only with a reviewer the user
//! named. Without one a session runs in `regular`, says why, never saves the
//! fallback as its choice, and goes back to `auto` once a reload finds the
//! reviewer named.

use super::mode_persistence::opened_mode;
use super::*;

const NO_REVIEWER: &str = "rb.providers.register('anthropic')\n";
const REVIEWER: &str = "rb.providers.register('anthropic')\n\
    rb.opt.permissions = { modes = { auto = { reviewer = { provider = 'anthropic', model = 'claude-haiku-4-5' } } } }\n";

/// An engine whose `init.lua` is `init`, with a working directory.
fn engine_with(dir: &rb_testing::TestDir, init: &str) -> (Arc<Engine>, String) {
    let config = crate::testing::fake_config_in(dir, &["anthropic"]);
    std::fs::write(config.paths.init_lua_path(), init).unwrap();
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    (
        Arc::new(build_engine(config).unwrap()),
        cwd.to_string_lossy().into_owned(),
    )
}

fn unavailable(events: &[ServerEvent]) -> Vec<(String, Option<String>, Vec<String>)> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::ModeUnavailable {
                mode,
                fallback,
                missing,
                ..
            } => Some((mode.clone(), fallback.clone(), missing.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_session_with_a_named_reviewer_opens_in_auto() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(&dir, REVIEWER);
    let opened = app
        .open_session(None, "anthropic".into(), "m".into(), cwd)
        .await
        .unwrap();
    assert_eq!(opened_mode(&opened).1, "auto");
    assert!(unavailable(&opened).is_empty());
}

#[tokio::test]
async fn without_a_reviewer_a_session_runs_in_regular_and_says_why() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(&dir, NO_REVIEWER);
    let opened = app
        .open_session(None, "anthropic".into(), "m".into(), cwd)
        .await
        .unwrap();
    let id = opened_mode(&opened).0.to_string();
    assert_eq!(opened_mode(&opened).1, "regular");
    assert_eq!(
        unavailable(&opened),
        [(
            "auto".to_string(),
            Some("regular".to_string()),
            vec!["provider".to_string(), "model".to_string()]
        )]
    );
    assert_eq!(
        app.store.load(&id).await.unwrap().permission_mode,
        None,
        "the fallback is not the user's choice"
    );
    // A switch to auto is refused with the same reason, and the mode stays.
    let answer = app.set_permission_mode(&id, "auto".into()).await.unwrap();
    assert_eq!(
        unavailable(&answer),
        [(
            "auto".to_string(),
            None,
            vec!["provider".to_string(), "model".to_string()]
        )]
    );
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "regular"
    );
    // A start mode a headless client asks for is refused before anything
    // changes.
    let error = app
        .set_run_options(&id, None, None, None, None, Some("auto".into()), false)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("needs a reviewer"), "{error}");
}

#[tokio::test]
async fn naming_the_reviewer_and_reloading_brings_the_session_to_auto() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(&dir, NO_REVIEWER);
    let opened = app
        .open_session(None, "anthropic".into(), "m".into(), cwd)
        .await
        .unwrap();
    let id = opened_mode(&opened).0.to_string();
    // A reload that still finds no reviewer does not say so again.
    let events = app.reload_permissions(&id).await.unwrap();
    assert!(unavailable(&events).is_empty());
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "regular"
    );
    std::fs::write(app.paths.init_lua_path(), REVIEWER).unwrap();
    let events = app.reload_permissions(&id).await.unwrap();
    assert!(unavailable(&events).is_empty());
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "auto"
    );
}

#[tokio::test]
async fn a_mode_the_user_picked_after_the_fallback_stays_after_a_reload() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(&dir, NO_REVIEWER);
    let opened = app
        .open_session(None, "anthropic".into(), "m".into(), cwd)
        .await
        .unwrap();
    let id = opened_mode(&opened).0.to_string();
    app.set_permission_mode(&id, "regular".into())
        .await
        .unwrap();
    std::fs::write(app.paths.init_lua_path(), REVIEWER).unwrap();
    app.reload_permissions(&id).await.unwrap();
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "regular"
    );
}

#[tokio::test]
async fn a_saved_auto_resumes_in_regular_without_a_reviewer_and_stays_saved() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(&dir, REVIEWER);
    let opened = app
        .open_session(None, "anthropic".into(), "m".into(), cwd.clone())
        .await
        .unwrap();
    let id = opened_mode(&opened).0.to_string();
    app.set_permission_mode(&id, "auto".into()).await.unwrap();
    std::fs::write(app.paths.init_lua_path(), NO_REVIEWER).unwrap();
    let events = app
        .open_session(Some(id.clone()), "anthropic".into(), "m".into(), cwd)
        .await
        .unwrap();
    assert_eq!(opened_mode(&events).1, "regular");
    assert_eq!(unavailable(&events).len(), 1);
    assert_eq!(
        app.store
            .load(&id)
            .await
            .unwrap()
            .permission_mode
            .as_deref(),
        Some("auto")
    );
}

#[tokio::test]
async fn a_default_mode_that_needs_no_reviewer_runs_as_named() {
    let dir = rb_testing::TestDir::new();
    let init = format!("{NO_REVIEWER}rb.opt.permissions = {{ default_mode = 'plan' }}\n");
    let (app, cwd) = engine_with(&dir, &init);
    let opened = app
        .open_session(None, "anthropic".into(), "m".into(), cwd)
        .await
        .unwrap();
    assert_eq!(
        opened_mode(&opened).1,
        "plan",
        "a mode with no reviewer runs as named"
    );
    assert!(unavailable(&opened).is_empty());
}
