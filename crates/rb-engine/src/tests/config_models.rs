//! Offline evidence at the provider boundary, not just configuration snapshots.
use super::*;
use rb_providers::testing::{ScriptedProvider, stop, text};

// Environment cases run in isolated copies of this test binary; no test
// mutates the shared process environment.
#[tokio::test]
async fn modular_models_default_consumers() {
    const CHILD: &str = "RB_TEST_MODEL_SELECTION_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // The four cases run at once: each starts an engine of its own.
        let dirs: Vec<(&str, TestDir)> = ["lua", "provider", "model", "both"]
            .into_iter()
            .map(|case| (case, TestDir::new()))
            .collect();
        let children: Vec<_> = dirs
            .iter()
            .map(|(case, dir)| {
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "tests::config_models::modular_models_default_consumers",
                        "--nocapture",
                    ])
                    .env(CHILD, case)
                    .env("RUSTBUCKET_CONFIG_DIR", dir.path())
                    .env("RUSTBUCKET_DATA_DIR", dir.path())
                    .env("RUSTBUCKET_CACHE_DIR", dir.path().join("cache"))
                    .env("RUSTBUCKET_DISABLE_MODELS_FETCH", "1")
                    .env_remove("RUSTBUCKET_PROVIDER")
                    .env_remove("RUSTBUCKET_MODEL")
                    .env_remove("ANTHROPIC_API_KEY")
                    .env_remove("ZAI_API_KEY")
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                if matches!(*case, "provider" | "both") {
                    command.env("RUSTBUCKET_PROVIDER", "zai");
                }
                if matches!(*case, "model" | "both") {
                    command.env("RUSTBUCKET_MODEL", "environment");
                }
                command.spawn().unwrap()
            })
            .collect();
        for ((case, _), child) in dirs.iter().zip(children) {
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{case}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let case = std::env::var(CHILD).unwrap();
    let mut config = AppConfig::load().unwrap();
    // The host's own selection, below the environment and below Lua.
    if std::env::var_os("RUSTBUCKET_PROVIDER").is_none() {
        config.settings.provider = crate::config::providers::ProviderId::Anthropic;
    }
    if std::env::var_os("RUSTBUCKET_MODEL").is_none() {
        config.settings.model = "legacy".into();
    }
    crate::testing::store_env_key(&config.paths, "ANTHROPIC_API_KEY", "test-key");
    crate::testing::store_env_key(&config.paths, "ZAI_API_KEY", "test-key");
    let init = config.paths.config_dir.join("init.lua");
    let declarations = r#"
        local function register()
            rb.providers.register('anthropic')
            rb.providers.register('zai')
        end
        register()
    "#;
    let write = |selection: &str| {
        std::fs::write(&init, format!("{declarations}\n{selection}")).unwrap();
    };
    write("rb.opt.models = { provider='openai', default='anthropic/lua' }");
    let expected = match case.as_str() {
        "provider" => ("zai", "legacy"),
        "model" => ("anthropic", "environment"),
        "both" => ("zai", "environment"),
        _ => ("anthropic", "lua"),
    };
    let engine = Arc::new(build_engine(config).unwrap());
    assert_default_consumer(&engine, expected).await;
    // A client/CLI's explicit selection is independent of the Lua default.
    let explicit = open_model_session(&engine, ("anthropic", "cli")).await;
    write("rb.opt.models = { default='zai/changed' }");
    engine.reload_daemon_scripts().await.unwrap();
    assert_default_consumer(
        &engine,
        if case == "lua" {
            ("zai", "changed")
        } else {
            expected
        },
    )
    .await;
    assert_eq!(
        engine.session_selection(&explicit).await,
        ("anthropic".into(), "cli".into())
    );
    write("");
    engine.reload_daemon_scripts().await.unwrap();
    assert_default_consumer(
        &engine,
        if case == "lua" {
            ("anthropic", "legacy")
        } else {
            expected
        },
    )
    .await;
    // Persisted interactive intent remains above the implicit Lua default.
    engine
        .set_model(&explicit, "claude-sonnet-4-5".into())
        .await
        .unwrap();
    write("rb.opt.models = { default='zai/changed' }");
    engine.reload_daemon_scripts().await.unwrap();
    assert_default_consumer(&engine, ("anthropic", "claude-sonnet-4-5")).await;
    assert_eq!(
        engine.session_selection(&explicit).await.1,
        "claude-sonnet-4-5"
    );
    // Removing registrations must not manufacture an active provider, even
    // when a saved selection or the legacy settings still name one.
    std::fs::write(&init, "rb.opt.models = { default='anthropic/missing' }").unwrap();
    engine.reload_daemon_scripts().await.unwrap();
    assert_eq!(
        engine.default_selection().await,
        (String::new(), String::new())
    );
    assert_eq!(
        engine.session_selection("unselected").await,
        (String::new(), String::new())
    );
}

async fn open_model_session(engine: &Arc<Engine>, selection: (&str, &str)) -> String {
    let events = engine
        .open_session(
            None,
            selection.0.into(),
            selection.1.into(),
            scratch_dir().display().to_string(),
        )
        .await
        .unwrap();
    events
        .into_iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn reload_changes_the_retry_after_cap_on_an_open_session() {
    use futures_util::StreamExt;
    use rb_providers::{ProviderEvent, ProviderRequest};

    let mut config = fake_config();
    config.settings.models_fetch_enabled = false;
    config.settings.max_retries = 2;
    let init = config.paths.config_dir.join("init.lua");
    let source = r#"
        rb.providers.add {
            name = "limited", kind = "fake", default_model = "model",
            options = { schedule = { 429 }, cycle = true, retry_after = 20 },
        }
    "#;
    std::fs::write(&init, source).unwrap();
    let engine = Arc::new(build_engine(config).unwrap());
    let id = open_model_session(&engine, ("limited", "model")).await;
    for (config, expected) in [
        ("", 20),
        ("rb.opt.transport.max_retry_delay_secs = 5", 5),
        ("", 20),
    ] {
        std::fs::write(&init, format!("{source}\n{config}")).unwrap();
        engine.reload_config(&id).await.unwrap();
        let slot = engine.providers.selection(&id).await;
        let mut stream = slot
            .provider
            .send(ProviderRequest {
                model: slot.model,
                ..Default::default()
            })
            .await
            .unwrap();
        let event = stream.next().await.unwrap().unwrap();
        assert!(
            matches!(event, ProviderEvent::Retry { delay, status: Some(429), .. }
            if delay == Duration::from_secs(expected)),
            "{event:?}"
        );
    }
}

async fn assert_default_consumer(engine: &Arc<Engine>, expected: (&str, &str)) {
    let selection = engine.default_selection().await;
    assert_eq!(selection, (expected.0.into(), expected.1.into()));
    let id = open_model_session(engine, (&selection.0, &selection.1)).await;
    assert_eq!(engine.session_selection(&id).await, selection);
}

pub(super) struct Capture {
    pub(super) provider: Arc<ScriptedProvider>,
    pub(super) http: std::sync::Mutex<Vec<(u32, Option<Duration>)>>,
}

impl rb_providers::ProviderFactory for Capture {
    fn kind(&self) -> &str {
        "capture"
    }

    fn build(
        &self,
        _: &ProviderConfig,
        _: Arc<dyn rb_providers::CredentialSource>,
        http: &rb_providers::HttpOptions,
    ) -> Result<Arc<dyn Provider>, rb_providers::ProviderError> {
        self.http
            .lock()
            .unwrap()
            .push((http.max_retries, http.stream.idle_timeout));
        Ok(self.provider.clone())
    }
}

#[tokio::test]
async fn modular_models_transport_reach_requests_and_reload_transactionally() {
    let mut config = fake_config();
    config.settings.models_fetch_enabled = false;
    config.settings.max_retries = 7;
    let baseline_retries = config.settings.max_retries;
    let init = config.paths.config_dir.join("init.lua");
    let registry = config.paths.config_dir.join("models.json");
    std::fs::write(&registry, r#"{"openai":{"models":{"explicit":{"id":"explicit","limit":{"context":54321,"output":9000}}}}}"#).unwrap();
    let source = r#"
        rb.opt.models = {
            provider = 'openai', default = 'openai/main', aliases = { small = { model = 'openai/little', effort = 'medium' } },
            reasoning_effort = 'high', max_output_tokens = 1234,
            registry = { fetch = false },
        }
        rb.opt.transport = { max_retries = 0, stream_idle_timeout_secs = 17 }
        rb.opt.ui.mouse = { enabled = false }
        local function register()
            rb.providers.add { name='openai', kind='capture', default_model='main' }
        end
        register()
    "#;
    let source = format!(
        "{source}\nrb.opt.models = {{ registry = {{ path = {:?} }} }}",
        registry.display().to_string()
    );
    std::fs::write(&init, source).unwrap();
    let provider = ScriptedProvider::streams(vec![
        vec![text("answer"), stop(None)],
        vec![text("small answer"), stop(None)],
    ]);
    let capture = Arc::new(Capture {
        provider: provider.clone(),
        http: Default::default(),
    });
    let mut kinds = rb_providers::ProviderKinds::builtin();
    kinds.register(capture.clone()).unwrap();
    let engine = Arc::new(
        Engine::builder(config.paths, config.settings)
            .bundled_plugins(crate::testing::bundled_plugins())
            .provider_kinds(kinds)
            .build()
            .unwrap(),
    );
    assert_eq!(
        engine.model_catalog().context_window("openai", "explicit"),
        Some(54321)
    );
    let events = engine
        .open_session(
            None,
            "openai".into(),
            "explicit".into(),
            scratch_dir().display().to_string(),
        )
        .await
        .unwrap();
    let id = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    engine
        .clone()
        .send_message(
            &id,
            vec![ContentBlock::Text { text: "hi".into() }],
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let requests = provider.requests();
    assert_eq!(requests[0].model, "explicit");
    assert_eq!(requests[0].max_tokens, Some(1234));
    assert_eq!(requests[0].reasoning_effort, ReasoningEffort::High);
    let state = engine
        .with_page_summary(&id, ToolState::for_session())
        .await;
    let small = state
        .get::<rb_tools::page_summary::PageSummaryHandle>()
        .expect("configured small model");
    assert_eq!(
        small.0.complete("system", "user", None).await.unwrap(),
        "small answer"
    );
    assert_eq!(provider.requests()[1].model, "little");
    assert_eq!(
        provider.requests()[1].reasoning_effort,
        ReasoningEffort::Medium
    );
    assert!(
        capture
            .http
            .lock()
            .unwrap()
            .iter()
            .all(|v| *v == (0, Some(Duration::from_secs(17))))
    );
    std::fs::write(&init, "rb.opt.transport={max_retries='bad'}").unwrap();
    engine
        .reload_daemon_scripts()
        .await
        .expect("an invalid option is reported, not refused");
    assert_eq!(
        engine.settings.read(|s| s.max_retries).await,
        baseline_retries,
        "the invalid option did not apply"
    );
    std::fs::write(&init, "rb.opt.ui.mouse={enabled=true}").unwrap();
    engine.reload_daemon_scripts().await.unwrap();
    assert_eq!(
        engine.settings.read(|s| s.max_retries).await,
        baseline_retries
    );
    assert_eq!(engine.settings.read(|s| s.max_output_tokens).await, None);
}
