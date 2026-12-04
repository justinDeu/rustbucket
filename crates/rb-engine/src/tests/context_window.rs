//! The context window notice.

use super::*;
use crate::providers::fmt_token_limit;

#[test]
fn fmt_token_limit_is_compact() {
    assert_eq!(fmt_token_limit(372_000), "372k");
    assert_eq!(fmt_token_limit(1_050_000), "1.05M");
    assert_eq!(fmt_token_limit(500), "500");
}

/// The served-vs-registry context-window notice fires when the backend serves a
/// smaller window than the registry advertises, and only once per session per
/// model (issue #96).
#[tokio::test]
async fn context_window_notice_fires_once_on_mismatch() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    // openai-chatgpt/gpt-5.4 is 400k in the registry; the subscription serves
    // 272k. Install the served override the live refresh would have.
    let mut windows = std::collections::HashMap::new();
    windows.insert("gpt-5.4".to_string(), 272_000);
    app.model_catalog()
        .set_served_windows("openai-chatgpt", windows);

    let first = app
        .providers
        .context_window_notice("s1", "openai-chatgpt", "gpt-5.4")
        .await;
    assert!(matches!(first, Some(ServerEvent::Info { .. })));

    // Same session + model: deduped.
    let second = app
        .providers
        .context_window_notice("s1", "openai-chatgpt", "gpt-5.4")
        .await;
    assert!(second.is_none());

    // A different session is warned independently.
    let other = app
        .providers
        .context_window_notice("s2", "openai-chatgpt", "gpt-5.4")
        .await;
    assert!(other.is_some());

    // A model with no served override matches the registry: no notice.
    let matching = app
        .providers
        .context_window_notice("s3", "openai-chatgpt", "gpt-5.4-mini")
        .await;
    assert!(matching.is_none());
}

#[tokio::test]
async fn context_window_warned_pruned_on_session_close() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let mut windows = std::collections::HashMap::new();
    windows.insert("gpt-5.4".to_string(), 272_000);
    app.model_catalog()
        .set_served_windows("openai-chatgpt", windows);

    let session = SessionRecord::new("openai-chatgpt", "gpt-5.4", "/tmp");
    let session_id = session.id.clone();
    app.insert_session_for_test(session).await;

    let first = app
        .providers
        .context_window_notice(&session_id, "openai-chatgpt", "gpt-5.4")
        .await;
    assert!(first.is_some());

    app.close_session(&session_id).await.expect("close_session");

    // The dedup entry must not outlive the session (unbounded growth
    // otherwise); a reopened session with the same id warns again.
    let after_close = app
        .providers
        .context_window_notice(&session_id, "openai-chatgpt", "gpt-5.4")
        .await;
    assert!(after_close.is_some());
}

/// A window the user states in `init.lua` is the one in use. The notice says
/// where it came from and how it relates to what the provider serves.
#[tokio::test]
async fn context_window_notice_names_init_lua_when_the_user_states_the_window() {
    let config = fake_config();
    std::fs::write(
        config.paths.config_dir.join("init.lua"),
        "rb.providers.register('openai-chatgpt', { models = {\n\
           ['gpt-5.4'] = { context_window = 200000 },\n\
           ['gpt-5.4-mini'] = { context_window = 900000 } } })",
    )
    .unwrap();
    let app = Arc::new(build_engine(config).expect("build_engine"));
    let catalog = app.model_catalog();
    let served: std::collections::HashMap<String, u32> = [
        ("gpt-5.4".to_string(), 272_000),
        ("gpt-5.4-mini".to_string(), 272_000),
    ]
    .into();
    catalog.set_served_windows("openai-chatgpt", served);
    assert_eq!(
        catalog.context_window("openai-chatgpt", "gpt-5.4"),
        Some(200_000)
    );

    let message = |event: Option<ServerEvent>| match event {
        Some(ServerEvent::Info { message }) => message,
        other => panic!("expected a notice, got {other:?}"),
    };
    let smaller = message(
        app.providers
            .context_window_notice("s1", "openai-chatgpt", "gpt-5.4")
            .await,
    );
    assert!(smaller.contains("200k (init.lua)"), "{smaller}");
    assert!(smaller.contains("272k"), "{smaller}");
    let larger = message(
        app.providers
            .context_window_notice("s1", "openai-chatgpt", "gpt-5.4-mini")
            .await,
    );
    assert!(larger.contains("900k (init.lua)"), "{larger}");
    assert!(larger.contains("will fail"), "{larger}");
}
