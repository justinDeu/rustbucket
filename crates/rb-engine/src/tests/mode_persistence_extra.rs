use super::*;

#[tokio::test]
async fn mode_stamps_survive_cold_reopen_and_restart_with_new_incarnation() {
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
    let app = Arc::new(build_engine(config.clone()).unwrap());
    let cwd = dir.to_string_lossy().into_owned();
    let opened = app
        .open_session(None, "anthropic".into(), "model".into(), cwd.clone())
        .await
        .unwrap();
    let (id, _) = super::mode_persistence::opened_mode(&opened);
    let id = id.to_string();
    let stamp = |events: &[ServerEvent]| {
        events
            .iter()
            .find_map(|event| match event {
                ServerEvent::SessionOpened { mode_stamp, .. } => mode_stamp.clone(),
                _ => None,
            })
            .unwrap()
    };
    let first = stamp(&opened);
    let change = app.set_permission_mode(&id, "plan".into()).await.unwrap();
    let ServerEvent::PermissionModeChanged {
        mode_stamp: Some(changed),
        ..
    } = &change[0]
    else {
        panic!("stamped change")
    };
    assert!(changed.revision > first.revision);
    app.close_session(&id).await.unwrap();
    let reopened = app
        .open_session(
            Some(id.clone()),
            "anthropic".into(),
            "model".into(),
            cwd.clone(),
        )
        .await
        .unwrap();
    assert!(stamp(&reopened).revision > changed.revision);
    app.close_session(&id).await.unwrap();
    drop(app);
    let restarted = Arc::new(build_engine(config).unwrap());
    let reopened = restarted
        .open_session(Some(id), "anthropic".into(), "model".into(), cwd)
        .await
        .unwrap();
    assert_ne!(stamp(&reopened).incarnation, first.incarnation);
    assert_eq!(super::mode_persistence::opened_mode(&reopened).1, "plan");
}

#[tokio::test]
async fn mode_change_completes_during_a_provider_turn_and_survives_its_later_save() {
    struct HeldProvider {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl Provider for HeldProvider {
        async fn send(
            &self,
            _: rb_providers::ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            self.entered.notify_one();
            self.release.notified().await;
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            tx.send(Ok(rb_providers::ProviderEvent::MessageStart))
                .unwrap();
            tx.send(Ok(rb_providers::ProviderEvent::MessageStop {
                stop_reason: rb_providers::StopReason::EndTurn,
                usage: None,
            }))
            .unwrap();
            Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
        }
    }
    let dir = rb_testing::TestDir::new();
    let app = Arc::new(build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).unwrap());
    let opened = app
        .open_session(
            None,
            "anthropic".into(),
            "model".into(),
            dir.to_string_lossy().into_owned(),
        )
        .await
        .unwrap();
    let id = super::mode_persistence::opened_mode(&opened).0.to_string();
    let held = Arc::new(HeldProvider {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let mut slot = app.providers.selection(&id).await;
    slot.provider = held.clone();
    app.providers.select(&id, slot).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let turn = tokio::spawn({
        let app = app.clone();
        let id = id.clone();
        async move {
            app.run_turn_in(
                &id,
                tx,
                CancellationToken::new(),
                TurnMeta::default(),
                TurnInput::Continue,
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), held.entered.notified())
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        app.set_permission_mode(&id, "plan".into()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "plan"
    );
    held.release.notify_one();
    turn.await.unwrap().unwrap();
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
async fn resume_and_reload_interleaved_with_mode_selection_report_the_installed_mode() {
    struct PauseStart {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl rb_agent::hooks::Hooks for PauseStart {
        async fn session_start(&self, ctx: &SessionStartCtx) {
            if matches!(ctx.source, SessionSource::Resume | SessionSource::Reload) {
                self.entered.notify_one();
                self.release.notified().await;
            }
        }
    }
    let dir = rb_testing::TestDir::new();
    let pause = Arc::new(PauseStart {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let app = Arc::new(
        crate::testing::build_engine_with_hooks(
            crate::testing::fake_config_in(&dir, &["anthropic"]),
            pause.clone(),
        )
        .unwrap(),
    );
    let cwd = dir.to_string_lossy().into_owned();
    let opened = app
        .open_session(None, "anthropic".into(), "model".into(), cwd.clone())
        .await
        .unwrap();
    let id = super::mode_persistence::opened_mode(&opened).0.to_string();
    let resume = tokio::spawn({
        let app = app.clone();
        let id = id.clone();
        async move {
            app.open_session(Some(id), "anthropic".into(), "model".into(), cwd)
                .await
        }
    });
    pause.entered.notified().await;
    app.set_permission_mode(&id, "allow".into()).await.unwrap();
    pause.release.notify_one();
    let events = resume.await.unwrap().unwrap();
    let opened_stamp = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { mode_stamp, .. } => mode_stamp.clone(),
            _ => None,
        })
        .unwrap();
    assert!(opened_stamp.revision > 1);
    assert_eq!(super::mode_persistence::opened_mode(&events).1, "allow");
    assert_eq!(app.status_snapshot(&id).await.unwrap().mode, "allow");
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "allow"
    );

    let reload = tokio::spawn({
        let app = app.clone();
        let id = id.clone();
        async move { app.reload_permissions(&id).await }
    });
    pause.entered.notified().await;
    app.set_permission_mode(&id, "plan".into()).await.unwrap();
    pause.release.notify_one();
    let events = reload.await.unwrap().unwrap();
    assert!(events.iter().any(|event| matches!(event,
        ServerEvent::PermissionsReloaded { mode, .. } if mode == "plan"
    )));
    assert_eq!(app.status_snapshot(&id).await.unwrap().mode, "plan");
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "plan"
    );
}

#[tokio::test]
async fn rebuild_and_mode_selection_cannot_publish_a_stale_runtime() {
    let dir = rb_testing::TestDir::new();
    let app = Arc::new(build_engine(crate::testing::fake_config_in(&dir, &["anthropic"])).unwrap());
    let opened = app
        .open_session(
            None,
            "anthropic".into(),
            "model".into(),
            dir.to_string_lossy().into_owned(),
        )
        .await
        .unwrap();
    let id = super::mode_persistence::opened_mode(&opened).0.to_string();
    let lock = app.sessions.mode_lock(&id);
    let guard = lock.lock().await;
    let reload = tokio::spawn({
        let app = app.clone();
        let id = id.clone();
        async move { app.rebuild_runtime(&id, None, true).await }
    });
    tokio::task::yield_now().await;
    let change = tokio::spawn({
        let app = app.clone();
        let id = id.clone();
        async move { app.set_permission_mode(&id, "allow".into()).await }
    });
    drop(guard);
    tokio::time::timeout(Duration::from_secs(5), reload)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), change)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "allow"
    );
    assert_eq!(
        app.store
            .load(&id)
            .await
            .unwrap()
            .permission_mode
            .as_deref(),
        Some("allow")
    );
}
