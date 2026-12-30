use super::*;
use rb_providers::testing::{Script, ScriptedProvider, stop, text};
use rb_tools::page_summary::PageSummaryHandle;

/// A config whose `init.lua` also names the small model.
fn config_with_page_summary(named: Option<&str>) -> crate::config::AppConfig {
    let config = fake_config();
    if let Some(named) = named {
        let init = config.paths.config_dir.join("init.lua");
        let mut lua = std::fs::read_to_string(&init).unwrap_or_default();
        lua.push_str(&format!(
            "rb.opt.models.aliases = {{ small = {{ model = {named:?} }} }}\n"
        ));
        std::fs::write(&init, lua).expect("write init.lua");
    }
    config
}

#[tokio::test]
async fn tools_get_no_small_model_until_the_user_names_one() {
    let app = build_engine(config_with_page_summary(None)).expect("build_engine");
    let state = app.with_page_summary("s1", ToolState::for_session()).await;
    assert!(state.get::<PageSummaryHandle>().is_none());
}

#[tokio::test]
async fn a_named_small_model_answers_through_its_provider() {
    let app = build_engine(config_with_page_summary(Some(
        "anthropic/claude-sonnet-4-5",
    )))
    .expect("build_engine");
    // The session's own provider serves the named model, so the engine
    // hands the tools that provider.
    let provider = ScriptedProvider::streams(vec![vec![text("the "), text("answer"), stop(None)]]);
    app.providers.set_default_provider(provider.clone()).await;

    let state = app.with_page_summary("s1", ToolState::for_session()).await;
    let handle = state
        .get::<PageSummaryHandle>()
        .expect("a small model is configured");
    let reply = handle
        .0
        .complete("be brief", "what is 2+2?", None)
        .await
        .expect("complete");

    assert_eq!(reply, "the answer");
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "claude-sonnet-4-5");
    assert_eq!(requests[0].system[0].text, "be brief");
    assert!(requests[0].tools.is_empty());
    assert!(matches!(
        &requests[0].messages[0].content[0],
        ContentBlock::Text { text } if text == "what is 2+2?"
    ));
}

#[tokio::test]
async fn a_small_model_that_says_nothing_is_an_error() {
    let app = build_engine(config_with_page_summary(Some(
        "anthropic/claude-sonnet-4-5",
    )))
    .expect("build_engine");
    let provider = ScriptedProvider::streams(vec![vec![text("  "), stop(None)]]);
    app.providers.set_default_provider(provider).await;
    let state = app.with_page_summary("s1", ToolState::for_session()).await;
    let handle = state.get::<PageSummaryHandle>().expect("configured");
    let error = handle.0.complete("s", "u", None).await.unwrap_err();
    assert!(error.to_string().contains("no text"), "{error}");
}

#[tokio::test]
async fn cancelling_stops_the_small_model_request() {
    let app = build_engine(config_with_page_summary(Some(
        "anthropic/claude-sonnet-4-5",
    )))
    .expect("build_engine");
    let provider = ScriptedProvider::new(vec![Script::Hang]);
    app.providers.set_default_provider(provider).await;
    let state = app.with_page_summary("s1", ToolState::for_session()).await;
    let handle = state
        .get::<PageSummaryHandle>()
        .expect("configured")
        .clone();
    let token = CancellationToken::new();
    let mut request = handle.0.complete("s", "u", Some(&token));
    assert!(futures_util::poll!(&mut request).is_pending());
    token.cancel();
    let error = request.await.unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error}");
}

#[tokio::test]
async fn tools_get_the_page_converter_only_when_the_host_names_one() {
    use rb_tools::web_fetch::HtmlHelper;
    let none = build_engine(fake_config()).expect("build_engine");
    let runtime =
        SessionRuntime::new(std::path::Path::new("/nonexistent/init.lua"), None).expect("runtime");
    let state = none.with_host_values("s1", &runtime).await;
    assert!(state.get::<HtmlHelper>().is_none());

    let config = fake_config();
    let helper = HtmlHelper::new("/usr/bin/rustbucket", ["convert-html"]);
    let named = Engine::builder(config.paths, config.settings)
        .bundled_plugins(crate::testing::bundled_plugins())
        .html_helper(helper.clone())
        .build()
        .expect("build");
    let state = named.with_host_values("s1", &runtime).await;
    assert_eq!(state.get::<HtmlHelper>(), Some(&helper));
}

/// In plan mode, where shell calls run with no one approving them, the
/// session's processes start with the repository's git programs turned off.
/// Other modes leave git as the user configured it.
#[tokio::test]
async fn plan_mode_processes_run_git_without_the_repositorys_programs() {
    let app = build_engine(fake_config()).expect("build_engine");
    let runtime =
        SessionRuntime::new(std::path::Path::new("/nonexistent/init.lua"), None).expect("runtime");
    let dir = tempfile::tempdir().expect("tempdir");
    let protocol_allow = |state: ToolState| {
        let dir = dir.path().to_path_buf();
        async move {
            let exec = state.get::<Exec>().cloned().expect("an Exec");
            let spec = rb_tools::exec::shell_spec("git config --get protocol.allow", &dir);
            match exec.capture(spec, None).await.expect("capture") {
                rb_tools::exec::ExecOutcome::Completed(capture) => {
                    capture.stdout.text().trim().to_string()
                }
                other => panic!("expected a completed run, got {other:?}"),
            }
        }
    };

    runtime.set_mode("plan".to_string()).await;
    let plan = protocol_allow(app.with_host_values("s1", &runtime).await).await;
    assert_eq!(plan, "never");

    runtime.set_mode("regular".to_string()).await;
    let state = app.with_host_values("s1", &runtime).await;
    let regular = protocol_allow(state.clone()).await;
    assert_ne!(regular, "never");

    // One turn retains this very Exec across mode changes.
    runtime.set_mode("plan".to_string()).await;
    assert_eq!(protocol_allow(state.clone()).await, "never");
    runtime.set_mode("regular".to_string()).await;
    assert_ne!(protocol_allow(state).await, "never");
}

/// The reviewer is the provider and model the config names, and nothing
/// else: a missing half is an error, never the acting model or a provider's
/// default.
#[tokio::test]
async fn auto_reviewer_resolves_only_the_named_provider_and_model() {
    let app = build_engine(fake_config()).unwrap();
    let init = app.paths.config_dir.join("init.lua");
    let runtime = SessionRuntime::new(&init, None).unwrap();
    let provider = ScriptedProvider::streams(vec![vec![stop(None)]]);
    let parent = app.providers.selection("s1").await;
    app.providers.set_default_provider(provider).await;
    let state = app.with_host_values("s1", &runtime).await;
    let host = state.get::<rb_agent::auto::AutoReviewHandle>().unwrap();
    assert!(host.0.config("regular").is_none());
    assert!(host.0.config("auto").is_some());
    let named = rb_schema::auto_review::AutoReviewConfig {
        provider: Some(parent.name.clone()),
        model: Some(parent.model.clone()),
        ..Default::default()
    };
    let target = host.0.resolve(&named).await.unwrap();
    assert_eq!(
        (target.provider_name, target.model),
        (parent.name.clone(), parent.model.clone())
    );
    for half in [
        rb_schema::auto_review::AutoReviewConfig::default(),
        rb_schema::auto_review::AutoReviewConfig {
            provider: Some(parent.name.clone()),
            ..Default::default()
        },
        rb_schema::auto_review::AutoReviewConfig {
            model: Some(parent.model.clone()),
            ..Default::default()
        },
    ] {
        assert!(host.0.resolve(&half).await.is_err(), "{:?}", half.provider);
    }
    let unknown = rb_schema::auto_review::AutoReviewConfig {
        provider: Some("unknown-review-provider".into()),
        model: Some("m".into()),
        ..Default::default()
    };
    assert!(host.0.resolve(&unknown).await.is_err());
}

#[tokio::test]
async fn auto_audit_is_sanitized_durable_and_reloads_as_an_entry() {
    #[derive(Clone, Default)]
    struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let output = LogBuffer::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_env_filter("rustbucket::auto_review=info")
        .with_writer(move || writer.clone())
        .finish();
    // Scoped to this test's thread, and undone when the guard drops: a
    // process-wide default would take the log of every other test in the
    // process, and fail this one whenever another had installed its own. The
    // runtime of `#[tokio::test]` runs the test's tasks on this thread.
    let _log = tracing::subscriber::set_default(subscriber);
    let app = build_engine(fake_config()).unwrap();
    let mut session = rb_agent::session::SessionRecord::new("test", "test", ".");
    session.id = "audit-session".into();
    app.store.save_durable(&session).await.unwrap();
    let init = app.paths.config_dir.join("init.lua");
    let runtime = SessionRuntime::new(&init, None).unwrap();
    let state = app.with_host_values("audit-session", &runtime).await;
    let host = state.get::<rb_agent::auto::AutoReviewHandle>().unwrap();
    let config = rb_schema::auto_review::AutoReviewConfig {
        provider: Some("configured-provider".into()),
        model: Some("configured-model".into()),
        ..Default::default()
    };
    let report = rb_agent::auto::ReviewReport {
        verdict: rb_agent::auto::Review::Unavailable,
        reason: rb_agent::auto::ReviewReason::ProviderUnavailable,
        explanation: None,
        detail: None,
        attempts: Vec::new(),
        answered: false,
        provider: None,
        model: None,
        elapsed_ms: 19,
        input_bytes: 73,
        usage: None,
    };
    let audit = rb_agent::auto::AutoAuditRecord::reviewed(
        "tool-use-1",
        "audit-session",
        "turn-1",
        rb_agent::auto::AuditScope::Turn,
        "edit_file",
        &config,
        &report,
        rb_agent::auto::AuditCheckpoint::Applied,
    );
    // Another test's review can register the audit's log callsite on a
    // worker thread that has no subscriber while this one's is being set:
    // the callsite then caches "never" for every thread. Asking every
    // callsite again now, with this test's subscriber in place, settles it.
    tracing::callsite::rebuild_interest_cache();
    host.0.audit(&audit).await.unwrap();
    let skipped = rb_agent::auto::AutoAuditRecord::skipped(
        "tool-use-2",
        "audit-session",
        "turn-1",
        rb_agent::auto::AuditScope::ServedMcp,
        "shell",
        &config,
        rb_agent::auto::ReviewReason::ProviderUnavailable,
    );
    host.0.audit(&skipped).await.unwrap();
    let logged = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    for expected in [
        "Auto reviewer outcome",
        "decision=unavailable",
        "decision=skipped",
        "reason=provider_unavailable",
        "configured-provider",
        "configured-model",
        "tool-use-1",
        "tool-use-2",
        "review_accepted",
        "not_run",
    ] {
        assert!(logged.contains(expected), "missing {expected}: {logged}");
    }
    assert!(!logged.contains("owner-private"));
    assert!(!logged.contains("reviewer-private"));

    app.store.release("audit-session").await;

    let fresh = rb_agent::session::store::SessionStore::new(app.paths.sessions_dir.clone());
    let loaded = fresh.load("audit-session").await.unwrap();
    let entry = loaded
        .entries
        .iter()
        .find(|entry| entry.plugin == "rustbucket.core" && entry.kind == "auto_review")
        .unwrap();
    assert_eq!(entry.data["decision"], "unavailable");
    assert_eq!(entry.data["reason"], "provider_unavailable");
    assert_eq!(entry.data["reviewer"]["status"], "configured_unresolved");
    let persisted = serde_json::to_string(entry).unwrap();
    assert!(!persisted.contains("owner-private"));
    assert!(!persisted.contains("reviewer-private"));
}

#[tokio::test]
async fn auto_reviewer_registry_failure_still_produces_an_outcome() {
    let app = build_engine(fake_config()).unwrap();
    let init = app.paths.config_dir.join("init.lua");
    let runtime = Arc::new(SessionRuntime::new(&init, None).unwrap());
    let registry = runtime.host.providers_registry();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = registry.lock().unwrap();
            panic!("simulate failed provider registry");
        }))
        .is_err()
    );
    app.insert_runtime_for_test("unavailable-registry", runtime.clone())
        .await;
    let state = app.with_host_values("unavailable-registry", &runtime).await;
    let host = state
        .get::<rb_agent::auto::AutoReviewHandle>()
        .expect("registry failure must not silently omit the reviewer");
    let config = host.0.config("auto").unwrap();
    let report = rb_agent::auto::review_configured(
        host,
        &config,
        &["inspect workspace".into()],
        &rb_agent::auto::ReviewContext::owner(),
        "shell",
        &serde_json::json!({"command":"pwd"}),
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(report.verdict, rb_agent::auto::Review::Unavailable);
    assert_eq!(
        report.reason,
        rb_agent::auto::ReviewReason::ReviewerUnresolved
    );
    assert!(report.provider.is_none());
}

#[tokio::test(start_paused = true)]
async fn child_activity_only_summarizes_the_latest_five_labels() {
    let app = Arc::new(
        build_engine(config_with_page_summary(Some(
            "anthropic/claude-sonnet-4-5",
        )))
        .unwrap(),
    );
    let provider =
        ScriptedProvider::streams(vec![vec![text("Inspecting parser coverage."), stop(None)]]);
    app.providers.set_default_provider(provider.clone()).await;
    let mut preview = crate::activity::Preview::new(&app, "s1");
    preview.action("Old label".into());
    for n in 1..=5 {
        preview.action(format!("Read test-{n}.rs"));
    }
    assert_eq!(
        preview.next().await.as_deref(),
        Some("Inspecting parser coverage.")
    );
    let request = &provider.requests()[0];
    assert!(
        matches!(&request.messages[0].content[0], ContentBlock::Text { text }
        if !text.contains("Old label") && text.contains("test-1.rs") && text.contains("test-5.rs"))
    );
}

#[tokio::test(start_paused = true)]
async fn live_previews_only_use_the_configured_tier_and_coalesce_streams() {
    for configured in [false, true] {
        let named = configured.then_some("anthropic/claude-sonnet-4-5");
        let app = Arc::new(build_engine(config_with_page_summary(named)).unwrap());
        let provider =
            ScriptedProvider::streams(vec![vec![text("Checking parser coverage."), stop(None)]]);
        app.providers.set_default_provider(provider.clone()).await;
        let mut preview = crate::activity::Preview::new(&app, "s1");
        for _ in 0..8 {
            preview.observe(&ServerEvent::AssistantThinkingDelta {
                text: "Looking through the parser tests. ".repeat(12),
            });
        }
        let line = preview.next().await;
        assert_eq!(
            line.as_deref(),
            configured.then_some("Checking parser coverage.")
        );
        assert_eq!(provider.requests().len(), usize::from(configured));
        if configured {
            let request = &provider.requests()[0];
            assert_eq!(request.model, "claude-sonnet-4-5");
            assert!(request.tools.is_empty());
            assert_eq!(request.messages.len(), 1);
            assert!(
                matches!(&request.messages[0].content[0], ContentBlock::Text { text } if text.len() <= 1600)
            );
        }
        preview.observe(&ServerEvent::AssistantThinkingDelta {
            text: "More parser tests. ".repeat(8),
        });
        tokio::time::advance(Duration::from_secs(3)).await;
        assert!(futures_util::poll!(Box::pin(preview.next())).is_pending());
        preview.observe(&ServerEvent::AssistantTextDelta {
            text: "Done".into(),
        });
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(futures_util::poll!(Box::pin(preview.next())).is_pending());
    }
}
