//! The user's `models` option through the engine: boot, a served list, a
//! reload, and the paths a request takes to a driver.

use super::config_models::Capture;
use super::*;
use rb_providers::ModelList;
use rb_providers::testing::{ScriptedProvider, stop, text};

const P: &str = "openai-chatgpt";

/// A models function that clamps every window to `limit` and drops
/// `gpt-5.5-hidden` from the list.
fn clamp_function(limit: u32) -> String {
    format!(
        "rb.providers.register('{P}', {{ models = function(list)
           local kept = {{}}
           for _, m in ipairs(list) do
             if m.id ~= 'gpt-5.5-hidden' then
               if m.context_window and m.context_window > {limit} then m.context_window = {limit} end
               kept[#kept + 1] = m
             end
           end
           return kept
         end }})"
    )
}

fn engine_with_init(init: &str) -> (Arc<Engine>, AppConfig) {
    let config = fake_config();
    std::fs::write(config.paths.config_dir.join("init.lua"), init).unwrap();
    let engine = Arc::new(build_engine(config.clone()).expect("build_engine"));
    (engine, config)
}

#[tokio::test]
async fn switching_uses_the_registered_default_independent_of_catalog_order() {
    let (engine, _config) = engine_with_init(
        r#"rb.providers.add {
            name = "custom", kind = "fake", default_model = "model-b",
            models = { "model-a", "model-b" },
        }"#,
    );
    engine
        .providers
        .record_model_listing(
            "custom",
            false,
            rb_providers::ModelListing::Listed(ModelList {
                slugs: vec!["model-a".into(), "model-b".into()],
                ..Default::default()
            }),
        )
        .await;
    let listing = engine.list_models(Some("custom"), None).await.unwrap();
    assert_eq!(listing.models, ["model-a", "model-b"]);
    assert_eq!(listing.current, "model-b");
    let events = engine.set_provider("s", "custom".into()).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::ProviderChanged { model, .. } if model == "model-b"))
    );
    assert_eq!(engine.providers.selection("s").await.model, "model-b");
}

#[tokio::test]
async fn an_empty_model_filter_does_not_restore_the_registered_default() {
    let (engine, _config) = engine_with_init(
        r#"rb.providers.add {
            name = "custom", kind = "fake", default_model = "model-b",
            models = function(_) return {} end,
        }"#,
    );
    assert!(engine.list_models(Some("custom"), None).await.is_err());
}

async fn until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    for _ in 0..200 {
        if let Some(found) = probe() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never saw: {what}");
}

/// The models function runs after the catalog is published, so a reader that
/// asks while it runs gets the catalog without waiting for Lua. A function
/// that held the readers could deadlock boot against a daemon handler that
/// holds the VM while it waits for the catalog. The function blocks on a
/// gate the test holds — a spin on `os.clock` would make the reader's answer
/// race the machine's load against a wall-clock bound. Here the reader is
/// answered while the function is provably still blocked, and no elapsed
/// time is measured.
#[tokio::test]
async fn a_slow_models_function_does_not_hold_up_readers_at_boot() {
    let entered = rb_script::script::test_bindings::open_gate("models-fn");
    let init = format!(
        "rb.providers.register('{P}', {{ models = function(list)
           __wait_gate('models-fn')
           for _, m in ipairs(list) do m.context_window = 111111 end
           return list
         end }})"
    );
    let (engine, _) = engine_with_init(&init);
    // The function has started and is blocked in the gate: everything the
    // test asks from here happens while it runs.
    entered
        .recv_timeout(Duration::from_secs(10))
        .expect("the models function started");
    let (done, got) = std::sync::mpsc::channel();
    let reader = engine.clone();
    std::thread::spawn(move || {
        let catalog = reader.model_catalog();
        done.send(catalog.context_window(P, "gpt-5.5")).unwrap();
    });
    let window = got
        .recv_timeout(Duration::from_secs(10))
        .expect("the reader got the catalog without the function");
    // Not yet: the function is still blocked, so the registry's window stands.
    assert_ne!(window, Some(111_111));
    rb_script::script::test_bindings::release_gate("models-fn");
    until("the function's window", || {
        (engine.model_catalog().context_window(P, "gpt-5.5") == Some(111_111)).then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_models_function_applies_at_boot_after_a_served_list_and_across_a_reload() {
    let (engine, config) = engine_with_init(&clamp_function(100_000));
    let catalog = engine.model_catalog();
    until("the clamp at boot", || {
        (catalog.context_window(P, "gpt-5.5") == Some(100_000)).then_some(())
    })
    .await;

    // The served list arrives later: the function runs over it again.
    engine
        .providers
        .record_model_listing(
            P,
            false,
            rb_providers::ModelListing::Listed(ModelList {
                slugs: vec![
                    "gpt-5.5".into(),
                    "gpt-5.5-mini".into(),
                    "gpt-5.5-hidden".into(),
                ],
                context_windows: [
                    ("gpt-5.5".to_string(), 372_000),
                    ("gpt-5.5-mini".to_string(), 500_000),
                ]
                .into(),
            }),
        )
        .await;
    assert_eq!(catalog.context_window(P, "gpt-5.5"), Some(100_000));
    assert_eq!(catalog.context_window(P, "gpt-5.5-mini"), Some(100_000));
    let (models, _) = engine
        .providers
        .list_models(Some(P), None)
        .await
        .map(|l| (l.models, ()))
        .unwrap();
    assert_eq!(models, ["gpt-5.5", "gpt-5.5-mini"]);

    // The menu the function made is the menu a switch or a spawn validates
    // against: a model it removed is refused, one it kept is not.
    engine
        .providers
        .validate_model(P, "gpt-5.5-mini")
        .await
        .unwrap();
    let error = engine
        .providers
        .validate_model(P, "gpt-5.5-hidden")
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("not available"), "{error}");

    // A reload builds the catalog again from the new file, runs the function
    // before the swap, and keeps the served windows learned so far.
    std::fs::write(
        config.paths.config_dir.join("init.lua"),
        clamp_function(50_000),
    )
    .unwrap();
    engine.reload_daemon_scripts().await.unwrap();
    let after = engine.model_catalog();
    assert_eq!(after.context_window(P, "gpt-5.5"), Some(50_000));
    assert_eq!(after.served_context_window(P, "gpt-5.5"), Some(372_000));
    assert_eq!(after.context_window(P, "gpt-5.5-mini"), Some(50_000));
}

#[tokio::test]
async fn a_failing_models_function_reaches_the_engines_diagnostics_and_clears_when_it_works() {
    let (engine, config) = engine_with_init(&format!(
        "rb.providers.register('{P}', {{ models = function(list) error('no models today') end }})"
    ));
    let lines = until("the diagnostic", || {
        let lines = engine.startup_diagnostics();
        lines
            .iter()
            .any(|l| l.contains("no models today"))
            .then_some(lines)
    })
    .await;
    assert!(lines.iter().any(|l| l.contains(P)), "{lines:?}");

    std::fs::write(
        config.paths.config_dir.join("init.lua"),
        clamp_function(100_000),
    )
    .unwrap();
    engine.reload_daemon_scripts().await.unwrap();
    assert!(
        !engine
            .startup_diagnostics()
            .iter()
            .any(|l| l.contains("no models today")),
        "{:?}",
        engine.startup_diagnostics()
    );
}

#[tokio::test]
async fn rb_opt_models_registry_reaches_the_models_source_at_boot_and_reload() {
    let config = fake_config();
    let init = config.paths.config_dir.join("init.lua");
    let write = |path: &str, url: &str| {
        std::fs::write(
            &init,
            format!(
                "rb.opt.models = {{ registry = {{ path = {path:?}, url = {url:?}, fetch = false }} }}"
            ),
        )
        .unwrap();
    };
    write("/models/one.json", "https://one.example/api.json");
    let engine = Arc::new(build_engine(config.clone()).expect("build_engine"));
    let source = |engine: &Arc<Engine>| {
        let engine = engine.clone();
        async move {
            let paths = engine.paths.clone();
            engine.settings.read(|s| s.models_source(&paths)).await
        }
    };
    let first = source(&engine).await;
    assert_eq!(first.path_override, Some("/models/one.json".into()));
    assert_eq!(first.url.as_deref(), Some("https://one.example/api.json"));
    assert!(!first.fetch_enabled);

    write("/models/two.json", "https://two.example/api.json");
    engine.reload_daemon_scripts().await.unwrap();
    let second = source(&engine).await;
    assert_eq!(second.path_override, Some("/models/two.json".into()));
    assert_eq!(second.url.as_deref(), Some("https://two.example/api.json"));
}

/// A driver the engine builds carries the model's rules, so every caller
/// that sends through it is bound, not only the turn loop.
#[tokio::test]
async fn side_requests_and_compactions_carry_the_models_effort_rules() {
    let config = fake_config();
    std::fs::write(
        config.paths.config_dir.join("init.lua"),
        "rb.providers.add { name='openai', kind='capture', default_model='main',
           models = { main = { efforts = { 'high' }, default_effort = 'high' } } }
         rb.opt.models.aliases = { small = { model = 'openai/main' } }",
    )
    .unwrap();
    let provider = ScriptedProvider::streams(vec![
        vec![text("small answer"), stop(None)],
        vec![text("the summary"), stop(None)],
    ]);
    let capture = Arc::new(Capture {
        provider: provider.clone(),
        http: Default::default(),
    });
    let mut kinds = rb_providers::ProviderKinds::builtin();
    kinds.register(capture).unwrap();
    let engine = Arc::new(
        Engine::builder(config.paths, config.settings)
            .bundled_plugins(crate::testing::bundled_plugins())
            .provider_kinds(kinds)
            .build()
            .unwrap(),
    );
    let events = engine
        .open_session(
            None,
            "openai".into(),
            "main".into(),
            scratch_dir().display().to_string(),
        )
        .await
        .unwrap();
    let id = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened {
                session_id,
                reasoning_effort,
                ..
            } => {
                // The status reports what requests carry, not the config's
                // medium.
                assert_eq!(*reasoning_effort, Some(ReasoningEffort::High));
                Some(session_id.clone())
            }
            _ => None,
        })
        .unwrap();

    // A title or any other small-model call asks for low.
    let state = engine
        .with_page_summary(&id, ToolState::for_session())
        .await;
    let small = state
        .get::<rb_tools::page_summary::PageSummaryHandle>()
        .expect("a small model");
    small.0.complete("system", "user", None).await.unwrap();
    assert_eq!(
        provider.requests()[0].reasoning_effort,
        ReasoningEffort::High
    );

    // So does a compaction.
    {
        let session = engine.get_session(&id).await.unwrap();
        let mut session = session.lock().await;
        for turn in 0..4 {
            session
                .messages
                .push(TranscriptMessage::user_text(format!("question {turn}")));
            session
                .messages
                .push(TranscriptMessage::assistant_text(format!("answer {turn}")));
        }
    }
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    engine
        .clone()
        .compact_session(&id, None, tx, CancellationToken::new())
        .await
        .unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[1].reasoning_effort, ReasoningEffort::High);

    // A client that sets another level is told what it gets.
    let events = engine
        .set_reasoning_effort(&id, ReasoningEffort::Low)
        .await
        .unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        ServerEvent::ReasoningEffortChanged {
            effort: ReasoningEffort::High
        }
    )));
    assert_eq!(
        engine.session_reasoning_effort(&id).await,
        Some(ReasoningEffort::High)
    );
}

/// A map entry on a provider with no model list of its own adds a model. It
/// does not stand in for the registry's list, which validation, spawns and
/// the small-model search all read.
#[tokio::test]
async fn a_map_entry_on_a_thin_provider_leaves_the_registry_models_valid() {
    let (engine, _) = engine_with_init(
        "rb.providers.register('zai-coding', { models = { ['glm-custom'] = { context_window = 100000 } } })",
    );
    assert!(engine.providers.cached_models("zai-coding").await.is_none());
    engine
        .providers
        .validate_model("zai-coding", "glm-4.7")
        .await
        .unwrap();
    engine
        .providers
        .validate_model("zai-coding", "glm-custom")
        .await
        .unwrap();
    assert_eq!(
        engine
            .model_catalog()
            .context_window("zai-coding", "glm-custom"),
        Some(100_000)
    );
    let catalog = engine.model_catalog();
    let models = &catalog.get_provider("zai-coding").unwrap().models;
    assert!(models.contains(&"glm-4.7".to_string()), "{models:?}");
    assert_eq!(models.last().map(String::as_str), Some("glm-custom"));
}
