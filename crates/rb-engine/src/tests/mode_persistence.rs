use super::*;

pub(super) fn opened_mode(events: &[ServerEvent]) -> (&str, &str) {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened {
                session_id,
                permission_mode,
                ..
            } => Some((session_id.as_str(), permission_mode.as_str())),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn selected_modes_survive_loaded_cold_and_recent_resumes() {
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
    std::fs::write(
        config.paths.init_lua_path(),
        format!(
            "{}\n{}",
            "rb.providers.register('anthropic')\nrb.permissions.register_mode('Auto', { default = 'ask', rules = {} })",
            crate::testing::REGULAR_WITH_REVIEWER
        ),
    )
    .unwrap();
    let app = Arc::new(build_engine(config.clone()).unwrap());
    for mode in ["auto", "plan", "Auto"] {
        let cwd = dir.join(mode);
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_string_lossy().into_owned();
        let opened = app
            .open_session(
                None,
                "anthropic".into(),
                "claude-sonnet-4-5".into(),
                cwd.clone(),
            )
            .await
            .unwrap();
        let id = opened_mode(&opened).0.to_string();
        assert_eq!(opened_mode(&opened).1, "regular");
        app.set_permission_mode(&id, mode.into()).await.unwrap();
        {
            let handle = app.get_session(&id).await.unwrap();
            let mut record = handle.lock().await;
            record.messages.push(TranscriptMessage::user_text("hello"));
            app.log.save(&record).await.unwrap();
        }
        assert_eq!(
            app.store
                .load(&id)
                .await
                .unwrap()
                .permission_mode
                .as_deref(),
            Some(mode)
        );
        for engine in [&app] {
            let events = engine
                .open_session(
                    Some(id.clone()),
                    "anthropic".into(),
                    "other".into(),
                    cwd.clone(),
                )
                .await
                .unwrap();
            assert_eq!(opened_mode(&events).1, mode);
            assert_eq!(engine.status_snapshot(&id).await.unwrap().mode, mode);
        }
        let recent = app
            .open_session(
                Some(String::new()),
                "anthropic".into(),
                "other".into(),
                cwd.clone(),
            )
            .await
            .unwrap();
        assert_eq!(opened_mode(&recent), (id.as_str(), mode));
        app.close_session(&id).await.unwrap();
        let cold = Arc::new(build_engine(config.clone()).unwrap());
        let events = cold
            .open_session(
                Some(id.clone()),
                "anthropic".into(),
                "other".into(),
                cwd.clone(),
            )
            .await
            .unwrap();
        assert_eq!(opened_mode(&events).1, mode);
        assert_eq!(cold.status_snapshot(&id).await.unwrap().mode, mode);
        cold.close_session(&id).await.unwrap();
    }
}

#[tokio::test]
async fn missing_saved_mode_resumes_in_the_default_mode_without_overwriting_the_saved_one() {
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
    let cwd = dir.to_string_lossy().into_owned();
    let app = Arc::new(build_engine(config).unwrap());
    let opened = app
        .open_session(None, "anthropic".into(), "model".into(), cwd.clone())
        .await
        .unwrap();
    let id = opened_mode(&opened).0.to_string();
    app.store.set_permission_mode(&id, "removed").await.unwrap();
    let events = app
        .open_session(Some(id.clone()), "anthropic".into(), "model".into(), cwd)
        .await
        .expect("a missing mode never refuses a resume");
    assert_eq!(opened_mode(&events).1, "regular");
    assert!(
        events.iter().any(|event| matches!(event,
            ServerEvent::MessageAdded { message }
                if format!("{:?}", message.content).contains("mode 'removed'"))),
        "the diagnostic names the mode"
    );
    assert_eq!(
        app.store.load(&id).await.unwrap().permission_mode,
        Some("removed".into())
    );
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "regular"
    );
}

#[tokio::test]
async fn live_resume_uses_store_mode_not_stale_record_when_custom_mode_is_removed() {
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
    std::fs::write(
        config.paths.init_lua_path(),
        format!(
            "{}\n{}",
            "rb.providers.register('anthropic')\nrb.permissions.register_mode('custom', { default = 'ask', rules = {} })",
            crate::testing::REGULAR_WITH_REVIEWER
        ),
    )
    .unwrap();
    let cwd = dir.to_string_lossy().into_owned();
    let app = Arc::new(build_engine(config.clone()).unwrap());
    let opened = app
        .open_session(None, "anthropic".into(), "model".into(), cwd.clone())
        .await
        .unwrap();
    let id = opened_mode(&opened).0.to_string();
    app.set_permission_mode(&id, "custom".into()).await.unwrap();
    // The record lock is deliberately not needed by mode selection.
    assert_eq!(
        app.get_session(&id)
            .await
            .unwrap()
            .lock()
            .await
            .permission_mode,
        None
    );
    app.set_permission_mode(&id, "auto".into()).await.unwrap();
    std::fs::write(
        config.paths.init_lua_path(),
        format!(
            "{}\n{}",
            "rb.providers.register('anthropic')",
            crate::testing::REGULAR_WITH_REVIEWER
        ),
    )
    .unwrap();
    let resumed = app
        .open_session(Some(id.clone()), "anthropic".into(), "model".into(), cwd)
        .await
        .unwrap();
    assert_eq!(opened_mode(&resumed).1, "auto");
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "auto"
    );
    assert_eq!(app.status_snapshot(&id).await.unwrap().mode, "auto");
}

#[tokio::test]
async fn legacy_records_use_runtime_default_and_explicit_run_mode_is_saved() {
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
    let cwd = dir.to_string_lossy().into_owned();
    let app = Arc::new(build_engine(config).unwrap());
    let record = SessionRecord::new("anthropic", "model", &cwd);
    let id = record.id.clone();
    app.store.save(&record).await.unwrap();
    let opened = app
        .open_session(Some(id.clone()), "anthropic".into(), "model".into(), cwd)
        .await
        .unwrap();
    assert_eq!(opened_mode(&opened).1, "regular");
    app.set_run_options(&id, None, None, None, None, Some("plan".into()), false)
        .await
        .unwrap();
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "plan"
    );
    assert_eq!(
        app.store
            .load(&id)
            .await
            .unwrap()
            .permission_mode
            .as_deref(),
        Some("plan")
    );
}

#[tokio::test]
async fn failed_mode_save_leaves_runtime_record_status_and_events_unchanged() {
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
    let app = Arc::new(build_engine(config).unwrap());
    let opened = app
        .open_session(
            None,
            "anthropic".into(),
            "model".into(),
            dir.to_string_lossy().into_owned(),
        )
        .await
        .unwrap();
    let id = opened_mode(&opened).0;
    let path = app.store.log_path(id);
    let backup = path.with_extension("backup");
    std::fs::rename(&path, &backup).unwrap();
    std::fs::create_dir(&path).unwrap();
    let err = app
        .set_permission_mode(id, "auto".into())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("append to"), "{err}");
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(backup, path).unwrap();
    assert_eq!(
        app.get_runtime(id).await.unwrap().current_mode().await,
        "regular"
    );
    assert_eq!(app.status_snapshot(id).await.unwrap().mode, "regular");
    assert_eq!(
        app.get_session(id)
            .await
            .unwrap()
            .lock()
            .await
            .permission_mode,
        None
    );
    assert_eq!(app.store.load(id).await.unwrap().permission_mode, None);
}
