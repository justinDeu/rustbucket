//! Providers and models: lists, selection, registration and its persistence,
//! reasoning effort.

use super::*;
use crate::config::providers::AuthMethod;

/// `list_models_all_providers` returns one flat list that spans every
/// *authenticated* registered provider, with each entry provider-qualified as
/// `provider/model`, and reports the active provider/model as `current`.
#[tokio::test]
async fn list_models_all_providers_spans_and_qualifies() {
    // Satisfy zai's auth via the stored fallback so the list deterministically
    // spans zai + anthropic regardless of the ambient `ZAI_API_KEY` env.
    let config = fake_config();
    crate::testing::store_env_key(&config.paths, "ZAI_API_KEY", "test-zai-key");
    let app = Arc::new(build_engine(config).expect("build_engine"));

    let ModelListing {
        provider,
        models,
        current,
        details,
        ..
    } = app.list_models_all_providers(None).await;

    assert_eq!(
        provider, "all",
        "aggregated list is not scoped to one provider"
    );
    assert!(!models.is_empty(), "aggregated list must contain models");

    // Every entry is provider-qualified.
    for m in &models {
        assert!(
            m.contains('/'),
            "aggregated entry `{m}` is not provider-qualified"
        );
    }

    // The list spans more than one provider and includes models that only
    // exist under distinct providers.
    assert!(
        models.iter().any(|m| m == "zai/glm-5"),
        "expected zai/glm-5 in {models:?}"
    );
    assert!(
        models.iter().any(|m| m == "anthropic/claude-opus-4-7"),
        "expected anthropic/claude-opus-4-7 in {models:?}"
    );
    let distinct_prefixes: std::collections::HashSet<&str> = models
        .iter()
        .filter_map(|m| m.split_once('/').map(|(p, _)| p))
        .collect();
    assert!(
        distinct_prefixes.len() >= 2,
        "aggregated list should span multiple providers, saw {distinct_prefixes:?}"
    );

    // `current` stays the bare active model id (consumers like the dictation
    // context expect an unqualified model name), even though the list entries
    // are provider-qualified.
    assert_eq!(current, app.default_selection().await.1);
    assert!(
        !current.contains('/'),
        "current model should be bare, got `{current}`"
    );

    // What the catalog knows of a model rides with the list, keyed the way
    // the list names it, and only for models the list holds.
    assert!(
        !details.is_empty(),
        "the catalog states figures for some models"
    );
    assert!(
        details.keys().all(|id| models.contains(id)),
        "a detail is keyed by a listed, qualified id: {:?}",
        details.keys().collect::<Vec<_>>()
    );
    let opus = details
        .get("anthropic/claude-opus-4-7")
        .expect("the catalog knows the Anthropic model");
    assert!(opus.context_window.is_some_and(|window| window >= 200_000));
    assert!(opus.input_per_mtok.is_some() && opus.output_per_mtok.is_some());
    assert!(opus.reasoning, "the catalog says the model reasons");
}

/// A list of one provider keys its details by the bare model name, as it
/// names the models.
#[tokio::test]
async fn list_models_of_one_provider_keys_details_by_the_bare_name() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let listing = app
        .list_models(Some("anthropic"), None)
        .await
        .expect("anthropic lists");
    assert!(
        listing.models.iter().any(|m| m == "claude-opus-4-7"),
        "{:?}",
        listing.models
    );
    assert!(listing.details.contains_key("claude-opus-4-7"));
    assert!(listing.details.keys().all(|id| !id.contains('/')));
}

/// A settings file the user broke by hand is not replaced by a model pick:
/// the switch holds for the session, and a notice names the file.
#[tokio::test]
async fn a_pick_over_a_settings_file_that_does_not_parse_is_not_saved() {
    let config = fake_config();
    let typo = r#"{ "opt": { "themes": { "default": "nord" }, } }"#;
    std::fs::write(config.paths.settings_path(), typo).unwrap();
    let app = Arc::new(build_engine(config.clone()).expect("build_engine"));
    let events = app
        .set_model("sess-typo", "openai-chatgpt/gpt-6-astra".to_string())
        .await
        .expect("the switch holds");
    assert_eq!(app.session_selection("sess-typo").await.0, "openai-chatgpt");
    assert!(
        events.iter().any(
            |event| matches!(event, ServerEvent::MessageAdded { message }
            if format!("{:?}", message.content).contains("settings.json is not a JSON object"))
        ),
        "{events:?}"
    );
    assert_eq!(
        std::fs::read_to_string(config.paths.settings_path()).unwrap(),
        typo
    );
}

/// A provider-qualified `/model <provider>/<model>` switches BOTH the active
/// provider and the model in one operation, and reports it via
/// `ProviderChanged`.
#[tokio::test]
async fn set_model_provider_qualified_switches_both() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));

    // Sanity: the default active provider is not the one we switch to.
    assert_ne!(
        app.session_selection("sess-qualified").await.0,
        "openai-chatgpt"
    );

    // `openai-chatgpt` is an openai-codex provider, so switching to it needs
    // no API key and performs no network model-refresh — ideal for a unit
    // test of the provider+model switch.
    let events = app
        .set_model("sess-qualified", "openai-chatgpt/gpt-6-astra".to_string())
        .await
        .expect("provider-qualified set_model");

    assert_eq!(events.len(), 1);
    let ServerEvent::ProviderChanged {
        provider, model, ..
    } = events.into_iter().next().unwrap()
    else {
        panic!("provider-qualified switch must emit ProviderChanged");
    };
    assert_eq!(provider, "openai-chatgpt");
    assert_eq!(model, "gpt-6-astra");

    // The active slot now reflects both the new provider and model.
    assert_eq!(
        app.session_selection("sess-qualified").await.0,
        "openai-chatgpt"
    );
    assert_eq!(
        app.session_selection("sess-qualified").await.1,
        "gpt-6-astra"
    );
}

/// Invariant: every model the aggregated picker lists for a provider is
/// accepted by `set_model` for that same provider. This guards the
/// listing/validation shared-source contract — both go through
/// `list_models(Some(provider))`, so a model shown in the picker can never
/// error as "unknown" on selection (including once #73 adds catalog models to
/// that path). Exercised with `anthropic`, which is always authenticated (its
/// key is optional at build) so it is reliably present in the filtered list.
#[tokio::test]
async fn picker_listed_models_are_all_selectable() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));

    // Pull the aggregated list and keep just this provider's qualified entries.
    let models = app.list_models_all_providers(None).await.models;
    let listed: Vec<String> = models
        .into_iter()
        .filter(|m| m.starts_with("anthropic/"))
        .collect();
    assert!(!listed.is_empty(), "picker should list anthropic models");

    // Each listed, provider-qualified entry must select without error.
    for entry in listed {
        app.set_model("sess-invariant", entry.clone())
            .await
            .unwrap_or_else(|e| panic!("picker-listed `{entry}` failed to select: {e}"));
    }
}

/// The aggregated picker spans *registered* providers only (issue #82),
/// replacing the interim auth-presence filter from #80. Unregistered catalog
/// entries never appear; registered entries appear regardless of whether their
/// credentials are currently present.
#[tokio::test]
async fn aggregated_list_spans_registered_providers_only() {
    // Register anthropic + zai; leave openai-chatgpt and zai-coding as
    // unregistered catalog entries.
    let app = Arc::new(
        build_engine(fake_config_registering(&["anthropic", "zai"])).expect("build_engine"),
    );
    let models = aggregated_models(&app).await;

    assert!(
        models.iter().any(|m| m.starts_with("anthropic/")),
        "registered anthropic should be listed: {models:?}"
    );
    assert!(
        models.iter().any(|m| m.starts_with("zai/")),
        "registered zai should be listed: {models:?}"
    );
    assert!(
        !models.iter().any(|m| m.starts_with("openai-chatgpt/")),
        "unregistered openai-chatgpt must be filtered: {models:?}"
    );
    assert!(
        !models.iter().any(|m| m.starts_with("zai-coding/")),
        "unregistered zai-coding must be filtered: {models:?}"
    );

    // Registering openai-chatgpt makes it appear even though no OAuth token is
    // stored — registration, not credential presence, gates the list now.
    let app2 = Arc::new(
        build_engine(fake_config_registering(&["anthropic", "openai-chatgpt"]))
            .expect("build_engine"),
    );
    let models2 = aggregated_models(&app2).await;
    assert!(
        models2.iter().any(|m| m.starts_with("openai-chatgpt/")),
        "registered openai-chatgpt should be listed regardless of token: {models2:?}"
    );
}

/// Helper: the flat, provider-qualified model list of the aggregated
/// listing.
async fn aggregated_models(app: &Arc<Engine>) -> Vec<String> {
    app.list_models_all_providers(None).await.models
}

/// A qualified model naming an unknown target provider is rejected against
/// that provider (not silently switched).
#[tokio::test]
async fn set_model_provider_qualified_unknown_provider_errors() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));

    // `gpt-5.4` is real but belongs to openai-chatgpt, not zai.
    let err = app
        .set_model("sess-x", "zai/gpt-5.4".to_string())
        .await
        .expect_err("model not offered by the qualified provider must error");
    assert!(
        err.to_string().contains("zai"),
        "error should name the target provider zai: {err}"
    );

    // The active provider is unchanged after the failed switch.
    assert_ne!(app.session_selection("sess-x").await.0, "zai");
}

/// A bare token that contains a slash whose prefix is NOT a registered
/// provider is treated as an active-provider model name (the slash
/// heuristic), so validation happens against the active provider — it does
/// not get misrouted into a provider switch.
#[tokio::test]
async fn set_model_slash_but_unknown_provider_stays_on_active_provider() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let active = app.session_selection("sess-y").await.0;

    let err = app
        .set_model("sess-y", "meta-llama/Llama-3".to_string())
        .await
        .expect_err("unknown model on active provider must error");
    // The error is scoped to the ACTIVE provider, proving the `/`-containing
    // token was not interpreted as a provider switch.
    assert!(
        err.to_string().contains(&active),
        "error should be scoped to active provider `{active}`: {err}"
    );
    assert_eq!(
        app.session_selection("sess-y").await.0,
        active,
        "provider must be unchanged"
    );
}

/// Graceful boot (issue #82/#83): the daemon starts with ZERO registered
/// providers. The configured default is unregistered, so there is no active
/// provider (empty name) and `/model` aggregation is empty — the TUI shows a
/// hint pointing at `/providers`.
#[tokio::test]
async fn boot_degrades_gracefully_with_zero_registrations() {
    let app = Arc::new(build_engine(fake_config_registering(&[])).expect("boot must succeed"));

    // No active provider until one is registered/selected.
    assert_eq!(
        app.session_selection("new").await.0,
        "",
        "no active provider name"
    );
    assert_eq!(app.session_selection("new").await.1, "", "no active model");

    // /model spans registered providers only → empty.
    let models = aggregated_models(&app).await;
    assert!(
        models.is_empty(),
        "aggregated model list must be empty with zero registrations: {models:?}"
    );
}

/// Switching to a catalog entry the user never registered errors with the
/// exact register() line, and leaves the active provider unchanged.
#[tokio::test]
async fn set_provider_to_unregistered_errors_with_register_hint() {
    let app =
        Arc::new(build_engine(fake_config_registering(&["anthropic"])).expect("build_engine"));
    let before = app.session_selection("sess").await.0;

    let err = app
        .set_provider("sess", "zai-coding".to_string())
        .await
        .expect_err("switching to an unregistered provider must error");
    let msg = err.to_string();
    assert!(
        msg.contains(r#"rb.providers.register("zai-coding")"#),
        "error names the exact register() line: {msg}"
    );
    assert_eq!(
        app.session_selection("sess").await.0,
        before,
        "provider unchanged"
    );
}

/// The provider-qualified `/model <provider>/<model>` form also errors on an
/// unregistered target, naming the register() line.
#[tokio::test]
async fn set_model_qualified_to_unregistered_errors_with_register_hint() {
    let app =
        Arc::new(build_engine(fake_config_registering(&["anthropic"])).expect("build_engine"));
    let err = app
        .set_model("sess", "zai-coding/glm-4.7".to_string())
        .await
        .expect_err("qualified switch to unregistered provider must error");
    assert!(
        err.to_string()
            .contains(r#"rb.providers.register("zai-coding")"#),
        "error names the exact register() line: {err}"
    );
}

/// Endpoint probing is gated to registered providers: an unregistered
/// openai-compat catalog entry (zai-coding) is never queued for verification,
/// even though it shares zai's key env and endpoint shape.
#[tokio::test]
async fn providers_to_verify_excludes_catalog_entries() {
    let config = fake_config_registering(&["zai", "anthropic"]);
    // Give zai a resolvable key so it qualifies for probing.
    crate::testing::store_env_key(&config.paths, "ZAI_API_KEY", "test-zai-key");
    let app = Arc::new(build_engine(config).expect("build_engine"));

    let to_verify = app.providers_to_verify().await;
    assert!(
        to_verify.iter().any(|p| p == "zai"),
        "registered openai-compat zai should be probed: {to_verify:?}"
    );
    assert!(
        !to_verify.iter().any(|p| p == "zai-coding"),
        "unregistered zai-coding must never be probed: {to_verify:?}"
    );
}

/// The /providers picker surfaces catalog entries as NotRegistered carrying the
/// exact register() line, while registered entries report their cred status.
#[tokio::test]
async fn list_providers_marks_catalog_entries_not_registered() {
    use rb_ipc::ProviderAuthStatus;

    let app =
        Arc::new(build_engine(fake_config_registering(&["anthropic"])).expect("build_engine"));
    let providers = app.list_providers(None).await.providers;

    let zai_coding = providers.iter().find(|p| p.name == "zai-coding").unwrap();
    assert_eq!(
        zai_coding.auth,
        ProviderAuthStatus::NotRegistered {
            register_hint: r#"rb.providers.register("zai-coding")"#.to_string(),
        },
        "unregistered catalog entry reports NotRegistered with the register line"
    );

    let anthropic = providers.iter().find(|p| p.name == "anthropic").unwrap();
    assert!(
        !matches!(anthropic.auth, ProviderAuthStatus::NotRegistered { .. }),
        "registered anthropic reports real auth status, not NotRegistered"
    );
}

/// In-app registration persists to the data dir and a rebooted daemon sees the
/// provider registered (source app) with its stored key present — no user Lua.
#[tokio::test]
async fn in_app_registration_persists_and_survives_reload() {
    use rb_ipc::{ProviderAuthStatus, RegisterAuthChoice};

    let config = fake_config_registering(&[]);
    let app = Arc::new(build_engine(config.clone()).expect("boot"));
    assert_eq!(
        app.session_selection("sess").await.0,
        "",
        "no active provider at boot"
    );

    // Register zai in-app by pasting a key. It becomes active immediately.
    app.register_provider(
        "sess",
        "zai".to_string(),
        RegisterAuthChoice::Stored {
            key: "sk-zai-123".to_string(),
        },
    )
    .await
    .expect("register zai");
    assert_eq!(
        app.session_selection("sess").await.0,
        "zai",
        "registered provider is active"
    );
    assert!(config.paths.state_path.exists(), "state.json written");
    assert!(config.paths.secrets_path.exists(), "secrets.json written");

    // A fresh daemon over the same data dir sees zai registered from the store.
    let app2 = Arc::new(build_engine(config).expect("reboot"));
    let providers = app2.list_providers(None).await.providers;
    let zai = providers.iter().find(|p| p.name == "zai").unwrap();
    assert_eq!(zai.source, "app", "registration source persisted as app");
    assert!(
        matches!(
            zai.auth,
            ProviderAuthStatus::StoredKey { present: true, .. }
        ),
        "stored key present after reload: {:?}",
        zai.auth
    );
    // Registered ⇒ switchable after reload (build uses the stored key).
    app2.set_provider("sess", "zai".to_string())
        .await
        .expect("registered provider switchable after reload");
}

/// A data dir written by an earlier build is copied into the new files when
/// the engine starts, and the registration and the key it held still work.
#[tokio::test]
async fn an_old_data_dir_is_copied_when_the_engine_starts() {
    use rb_ipc::ProviderAuthStatus;

    let config = fake_config_registering(&[]);
    let data = config.paths.data_dir.clone();
    std::fs::write(
        data.join("providers.json"),
        r#"{"providers":{"zai":{"auth":{"method":"stored"}}}}"#,
    )
    .unwrap();
    std::fs::write(
        data.join("credentials.json"),
        r#"{"keys":{"zai":"sk-old"}}"#,
    )
    .unwrap();
    std::fs::write(
        data.join("auth.json"),
        r#"{"openai":{"type":"oauth","refresh":"r","access":"a","expires":4000000000}}"#,
    )
    .unwrap();

    let app = Arc::new(build_engine(config.clone()).expect("boot"));
    let providers = app.list_providers(None).await.providers;
    let zai = providers.iter().find(|p| p.name == "zai").unwrap();
    assert_eq!(zai.source, "app");
    assert!(
        matches!(
            zai.auth,
            ProviderAuthStatus::StoredKey { present: true, .. }
        ),
        "{:?}",
        zai.auth
    );
    for old in ["providers.json", "auth.json", "credentials.json"] {
        assert!(data.join(old).exists(), "{old} is left where it was");
    }
    assert!(
        rb_providers::stored::CredentialsFile::at(&config.paths.secrets_path)
            .oauth("openai-chatgpt")
            .is_some(),
        "the sign-in is under its provider name"
    );
}

/// Stored keys are keyed by provider identity: zai and zai-coding share
/// ZAI_API_KEY in the catalog but hold distinct pasted keys.
#[tokio::test]
async fn stored_keys_are_isolated_per_provider() {
    use rb_ipc::RegisterAuthChoice;

    let app = Arc::new(build_engine(fake_config_registering(&[])).expect("boot"));
    app.register_provider(
        "s",
        "zai".to_string(),
        RegisterAuthChoice::Stored {
            key: "key-A".into(),
        },
    )
    .await
    .expect("register zai");
    app.register_provider(
        "s",
        "zai-coding".to_string(),
        RegisterAuthChoice::Stored {
            key: "key-B".into(),
        },
    )
    .await
    .expect("register zai-coding");

    let providers = app.providers.registry().await;
    let zai = providers.iter().find(|p| p.name == "zai").unwrap();
    let coding = providers.iter().find(|p| p.name == "zai-coding").unwrap();
    let stored_key = |p: &ProviderConfig| match &p.auth {
        AuthMethod::Stored { resolved } => resolved.clone(),
        other => panic!("expected a stored key, got {other:?}"),
    };
    assert_eq!(stored_key(zai).as_deref(), Some("key-A"));
    assert_eq!(stored_key(coding).as_deref(), Some("key-B"));
}

/// Registering with the env-var choice adopts the catalog's env var and marks
/// the source as app. Missing env value does not fail the registration.
#[tokio::test]
async fn register_with_env_uses_catalog_var() {
    use rb_ipc::RegisterAuthChoice;

    let app = Arc::new(build_engine(fake_config_registering(&[])).expect("boot"));
    app.register_provider("s", "zai".to_string(), RegisterAuthChoice::Env)
        .await
        .expect("register zai with env");

    let providers = app.providers.registry().await;
    let zai = providers.iter().find(|p| p.name == "zai").unwrap();
    assert_eq!(zai.api_key_env(), Some("ZAI_API_KEY"));
    assert_eq!(zai.source, crate::config::providers::ProviderSource::App);
    assert!(zai.registered);
}

/// Lua-declared registration wins over an app registration for the same
/// provider, and in-app re-registration of a Lua provider is refused.
#[tokio::test]
async fn lua_registration_wins_over_app() {
    use crate::config::providers::ProviderSource;
    use crate::config::registration::{PersistedAuth, RegistrationStore};
    use rb_ipc::RegisterAuthChoice;

    // anthropic is registered via init.lua (source lua).
    let config = fake_config_registering(&["anthropic"]);
    // Pre-seed a conflicting app registration in state.json.
    RegistrationStore::register(&config.paths.state_path, "anthropic", PersistedAuth::Stored)
        .unwrap();

    let app = Arc::new(build_engine(config).expect("boot"));
    let providers = app.providers.registry().await;
    let anthropic = providers.iter().find(|p| p.name == "anthropic").unwrap();
    assert_eq!(
        anthropic.source,
        ProviderSource::Lua,
        "Lua registration wins over the app record"
    );
    // Its auth stays the Lua/catalog env auth, not the app's Stored.
    assert_eq!(anthropic.api_key_env(), Some("ANTHROPIC_API_KEY"));

    // In-app re-registration is refused for a Lua-owned provider.
    let err = app
        .register_provider("s", "anthropic".to_string(), RegisterAuthChoice::OAuth)
        .await
        .expect_err("cannot override a Lua registration in-app");
    assert!(
        err.to_string().contains("init.lua"),
        "error points at the Lua registration: {err}"
    );
}

/// An explicit activation is persisted and restored as the active provider at
/// the next boot (last-active selection wins, issue #82/#83).
#[tokio::test]
async fn active_selection_persists_across_restart() {
    use rb_ipc::RegisterAuthChoice;

    // Only anthropic is Lua-registered. Register zai in-app with a *stored*
    // key: this keeps the test hermetic — CI runners have no ambient
    // ZAI_API_KEY and tests must not depend on (or mutate) process env — and it
    // exercises the stored-key resolution path. (A stored key on a Lua-Env
    // provider would be ignored, since Lua auth wins, so zai must not be
    // Lua-registered here.)
    let config = fake_config_registering(&["anthropic"]);
    let app = Arc::new(build_engine(config.clone()).expect("boot"));

    // Registering zai activates it (build uses the stored key) and records the
    // selection.
    app.register_provider(
        "sess",
        "zai".to_string(),
        RegisterAuthChoice::Stored {
            key: "sk-test-hermetic".to_string(),
        },
    )
    .await
    .expect("register + activate zai");
    assert_eq!(app.session_selection("sess").await.0, "zai");

    // A fresh daemon over the same data dir restores zai as active (registered
    // via the persisted app record + its stored key).
    let app2 = Arc::new(build_engine(config).expect("reboot"));
    assert_eq!(
        app2.session_selection("new").await.0,
        "zai",
        "last-active selection should be restored at boot"
    );
}

/// A persisted selection that names a since-unregistered provider is discarded
/// at boot; resolution falls through to the Lua/config default.
#[tokio::test]
async fn active_selection_for_unregistered_provider_falls_through() {
    use crate::config::registration::RegistrationStore;

    // Only anthropic is registered (via init.lua). Pre-seed a selection for
    // zai, which is NOT registered.
    let config = fake_config_registering(&["anthropic"]);
    RegistrationStore::record_selection(&config.paths.settings_path(), "zai", "glm-4.7").unwrap();

    let app = Arc::new(build_engine(config).expect("boot"));
    // zai is unregistered, so the selection is dropped and boot falls through
    // to the default (anthropic).
    assert_eq!(
        app.session_selection("new").await.0,
        "anthropic",
        "unregistered selection must be discarded, falling through to the default"
    );
}

/// A selection an older build kept in `state.json` moves to `settings.json`
/// at boot, keeps what else the state holds, and is restored from there.
#[tokio::test]
async fn a_selection_in_state_json_moves_to_settings_json() {
    let config = fake_config_registering(&["anthropic", "zai"]);
    // zai's key from the store, not the environment: without one the
    // selection cannot build and boot falls through to the default.
    crate::testing::store_env_key(&config.paths, "ZAI_API_KEY", "test-key");
    std::fs::create_dir_all(config.paths.state_path.parent().unwrap()).unwrap();
    std::fs::write(
        &config.paths.state_path,
        r#"{ "selection": { "provider": "zai", "model": "glm-4.7" }, "trust": { "/w": {} } }"#,
    )
    .unwrap();
    let app = Arc::new(build_engine(config.clone()).expect("boot"));
    assert_eq!(app.session_selection("new").await.0, "zai");
    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config.paths.state_path).unwrap()).unwrap();
    assert!(state.get("selection").is_none(), "{state}");
    assert!(state.get("trust").is_some(), "{state}");
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(config.paths.settings_path()).unwrap())
            .unwrap();
    assert_eq!(
        settings["model"],
        serde_json::json!({ "provider": "zai", "model": "glm-4.7" })
    );
}

/// With no persisted selection, boot uses the normal default-resolution chain
/// (Lua default_model / provider defaults), not a stored selection.
#[tokio::test]
async fn fresh_boot_uses_default_when_no_selection() {
    let config = fake_config(); // no selection written
    assert!(
        crate::config::registration::RegistrationStore::load(
            &config.paths.state_path,
            &config.paths.settings_path()
        )
        .selection
        .is_none(),
        "precondition: no selection on a fresh store"
    );
    let app = Arc::new(build_engine(config).expect("boot"));
    // config default provider is anthropic (registered) → active.
    assert_eq!(app.session_selection("new").await.0, "anthropic");
}

/// An explicit `/model <provider>` (or raw ListModels IPC) for an unregistered
/// catalog provider errors with the /providers hint — its static model list is
/// not enumerable (issue #82/#83).
#[tokio::test]
async fn list_models_for_unregistered_provider_errors() {
    let app = Arc::new(build_engine(fake_config_registering(&["anthropic"])).expect("boot"));
    let err = app
        .list_models(Some("zai-coding"), None)
        .await
        .expect_err("unregistered provider models must not enumerate");
    assert!(
        err.to_string().contains("/providers"),
        "error should point at /providers: {err}"
    );

    // A registered provider still lists fine.
    app.list_models(Some("anthropic"), None)
        .await
        .expect("registered provider lists models");
}

/// The live codex model fetch is token-gated: a *registered* openai-codex
/// provider with no stored OAuth token must not populate the cache (and must
/// not hit the network), leaving the static RegistryFilter fallback in effect
/// (issue #89). The fake config's `auth.json` never exists, so no token is
/// present.
#[tokio::test]
async fn codex_model_refresh_skips_without_token() {
    let app = Arc::new(
        build_engine(fake_config_registering(&["anthropic", "openai-chatgpt"])).expect("boot"),
    );
    // Registered, but no auth.json → no token → skip.
    app.refresh_models("openai-chatgpt").await;
    assert!(
        app.providers
            .cached_models("openai-chatgpt")
            .await
            .is_none(),
        "no live cache entry may be written without a stored token"
    );
}

/// Signing in again may change the account; the previous account's served
/// slugs and context windows must not survive in memory or on disk.
#[tokio::test]
async fn fresh_chatgpt_sign_in_invalidates_old_served_models() {
    use rb_providers::openai_models::{ServedModel, load_served_cache, save_served_cache};

    let dir = tempfile::tempdir().unwrap();
    let config = crate::testing::fake_config_in(dir.path(), &["anthropic", "openai-chatgpt"]);
    let data_dir = config.paths.cache_dir.clone();
    save_served_cache(
        &data_dir,
        "openai-chatgpt",
        &[ServedModel {
            slug: "former-account-only".into(),
            context_window: Some(40_000),
            ..Default::default()
        }],
    )
    .unwrap();
    let app = build_engine(config).unwrap();
    assert_eq!(
        app.list_models(Some("openai-chatgpt"), None)
            .await
            .unwrap()
            .models,
        ["former-account-only"]
    );
    assert_eq!(
        app.model_catalog()
            .served_context_window("openai-chatgpt", "former-account-only"),
        Some(40_000)
    );

    app.providers.invalidate_chatgpt_models().await;
    assert!(
        !app.list_models(Some("openai-chatgpt"), None)
            .await
            .unwrap()
            .models
            .contains(&"former-account-only".to_string())
    );
    assert_eq!(
        app.model_catalog()
            .served_context_window("openai-chatgpt", "former-account-only"),
        None
    );
    assert!(load_served_cache(&data_dir)["openai-chatgpt"].is_empty());
}

/// An *unregistered* openai-codex catalog entry is never fetched: registration
/// is the consent gate (issue #82), so `refresh_models` bails before the codex
/// path and the cache stays empty.
#[tokio::test]
async fn codex_model_refresh_skips_unregistered() {
    // openai-chatgpt is left unregistered (only anthropic is).
    let app = Arc::new(build_engine(fake_config_registering(&["anthropic"])).expect("boot"));
    app.refresh_models("openai-chatgpt").await;
    assert!(
        app.providers
            .cached_models("openai-chatgpt")
            .await
            .is_none(),
        "unregistered provider must never be fetched"
    );
}

/// `SetReasoningEffort` records the choice on the session, saves it, and
/// reports it. With nothing chosen the session runs at the config default.
#[tokio::test]
async fn set_reasoning_effort_persists_on_the_session() {
    use rb_providers::ReasoningEffort;
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let s = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let session_id = s.id.clone();
    app.insert_session_for_test(s).await;

    assert_eq!(
        app.session_reasoning_effort(&session_id).await,
        Some(ReasoningEffort::Medium),
        "the config default"
    );

    let events = app
        .set_reasoning_effort(&session_id, ReasoningEffort::High)
        .await
        .expect("set");
    assert!(matches!(
        events.as_slice(),
        [ServerEvent::ReasoningEffortChanged {
            effort: ReasoningEffort::High
        }]
    ));
    assert_eq!(
        app.session_reasoning_effort(&session_id).await,
        Some(ReasoningEffort::High)
    );
    let saved = app.store().load(&session_id).await.expect("saved");
    assert_eq!(saved.reasoning_effort, Some(ReasoningEffort::High));

    assert!(
        app.set_reasoning_effort("no-such-session", ReasoningEffort::Low)
            .await
            .is_err()
    );
}

/// A running turn holds the session. The request must not wait for it:
/// the change is reported at once and lands when the turn lets go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_reasoning_effort_does_not_wait_for_a_running_turn() {
    use rb_providers::ReasoningEffort;
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let s = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let session_id = s.id.clone();
    app.insert_session_for_test(s).await;

    let session = app.get_session(&session_id).await.expect("session");
    let turn = session.lock().await;
    let events = tokio::time::timeout(
        Duration::from_secs(2),
        app.set_reasoning_effort(&session_id, ReasoningEffort::Off),
    )
    .await
    .expect("answered while the turn runs")
    .expect("set");
    assert_eq!(events.len(), 1);
    assert_eq!(
        turn.reasoning_effort, None,
        "the running turn keeps its effort"
    );
    drop(turn);

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if session.lock().await.reasoning_effort == Some(ReasoningEffort::Off) {
            break;
        }
        assert!(Instant::now() < deadline, "the change never landed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Two sessions keep their own provider and model (D6). A model switch in one
/// leaves the other as it was and is recorded on the session that switched.
/// Each session's turn goes to its own provider with its own model, and each
/// books its response at its own model's price.
#[tokio::test]
async fn sessions_keep_their_own_provider_model_and_price() {
    use rb_agent::session::store::SessionStore;
    use rb_providers::testing::{ScriptedProvider, stop, text};
    use rb_schema::usage::{ModelPricing, Usage};

    const LEAD: &str = "claude-sonnet-4-5";
    const OTHER: &str = "claude-haiku-4-5-20251001";
    let config = fake_config();
    let sessions_dir = config.paths.sessions_dir.clone();
    let cwd = config.paths.data_dir.to_string_lossy().to_string();
    let app = Arc::new(build_engine(config).expect("build_engine"));
    let lead_price = app.model_catalog().pricing("anthropic", LEAD);
    let other_price = app.model_catalog().pricing("anthropic", OTHER);
    assert!(matches!(lead_price, ModelPricing::PerToken { .. }));
    assert!(matches!(other_price, ModelPricing::PerToken { .. }));
    assert_ne!(lead_price, other_price, "the two models cost differently");

    let mut ids = Vec::new();
    for _ in 0..2 {
        let events = app
            .open_session(None, "anthropic".into(), LEAD.into(), cwd.clone())
            .await
            .expect("open_session");
        ids.push(
            events
                .iter()
                .find_map(|e| match e {
                    ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
                    _ => None,
                })
                .expect("SessionOpened"),
        );
    }
    let (a, b) = (ids[0].clone(), ids[1].clone());

    app.set_model(&b, OTHER.to_string())
        .await
        .expect("set_model");
    assert_eq!(
        app.session_selection(&a).await,
        ("anthropic".into(), LEAD.into())
    );
    assert_eq!(
        app.session_selection(&b).await,
        ("anthropic".into(), OTHER.into())
    );
    // Read without taking the lock the engine holds.
    let saved = SessionStore::new(sessions_dir)
        .peek(&b)
        .await
        .expect("peek");
    assert_eq!(
        saved.model_name, OTHER,
        "the switch is recorded on the session"
    );

    let usage = Usage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..Usage::default()
    };
    let mut providers = Vec::new();
    for (id, model) in [(&a, LEAD), (&b, OTHER)] {
        let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(Some(usage.clone()))]]);
        app.providers
            .select(
                id,
                ProviderSlot {
                    provider: provider.clone(),
                    name: "anthropic".into(),
                    model: model.into(),
                },
            )
            .await;
        providers.push(provider);
    }
    for id in [&a, &b] {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.clone()
            .send_message(
                id,
                vec![ContentBlock::Text { text: "hi".into() }],
                tx,
                CancellationToken::new(),
            )
            .await
            .expect("send_message");
    }

    for (provider, model) in providers.iter().zip([LEAD, OTHER]) {
        let requests = provider.requests();
        assert_eq!(requests.len(), 1, "each provider answers its own session");
        assert_eq!(requests[0].model, model);
    }
    for (id, price) in [(&a, &lead_price), (&b, &other_price)] {
        let session = app.get_session(id).await.expect("session");
        let cost = session.lock().await.cost_usd;
        assert_eq!(cost, price.cost(&usage), "each session books its own price");
    }
}
