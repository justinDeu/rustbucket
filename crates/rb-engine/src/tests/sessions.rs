//! Session listing, rename, export, delete and resume.

use super::*;
use rb_schema::session::SessionTitle;

#[tokio::test]
async fn resume_keeps_saved_selection_in_slot_record_and_events() {
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic", "zai"]);
    // The zai provider needs its key to be selected: a stored one stands in
    // for the host's `ZAI_API_KEY`.
    crate::testing::store_env_key(&config.paths, "ZAI_API_KEY", "test-zai-key");
    let app = Arc::new(build_engine(config.clone()).unwrap());
    let cwd = dir.to_string_lossy().into_owned();
    let opened = app
        .open_session(
            None,
            "anthropic".into(),
            "claude-sonnet-4-5".into(),
            cwd.clone(),
        )
        .await
        .unwrap();
    let id = opened
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .unwrap();
    app.set_provider(&id, "zai".into()).await.unwrap();
    app.set_model(&id, "glm-4.7".into()).await.unwrap();
    let other = app
        .open_session(None, "anthropic".into(), "other-model".into(), cwd.clone())
        .await
        .unwrap();
    assert!(
        other
            .iter()
            .any(|e| matches!(e, ServerEvent::SessionOpened { .. }))
    );

    // Picker and startup send the other session's selection or the default.
    for engine in [&app, &Arc::new(build_engine(config).unwrap())] {
        let events = engine
            .open_session(
                Some(id.clone()),
                "anthropic".into(),
                "other-model".into(),
                cwd.clone(),
            )
            .await
            .unwrap();
        let saved = engine.store.load(&id).await.unwrap();
        let slot = engine.providers.selection(&id).await;
        assert_eq!(
            (&saved.provider_name, &saved.model_name),
            (&slot.name, &slot.model)
        );
        assert_eq!(
            (slot.name.as_str(), slot.model.as_str()),
            ("zai", "glm-4.7")
        );
        assert!(events.iter().any(|e| matches!(e, ServerEvent::SessionOpened { provider, model, .. } if provider.as_deref() == Some("zai") && model.as_deref() == Some("glm-4.7"))));
        assert_eq!(engine.status_snapshot(&id).await.unwrap().provider, "zai");
        engine.close_session(&id).await.unwrap();
    }
    for (override_provider, override_model, expected_provider, expected_model) in [
        (None, Some("explicit-model"), "zai", "explicit-model"),
        (Some("anthropic"), None, "anthropic", "claude-sonnet-4-5"),
        (
            Some("anthropic"),
            Some("both-model"),
            "anthropic",
            "both-model",
        ),
    ] {
        let events = app
            .open_session_with(
                Some(id.clone()),
                "anthropic".into(),
                "default-model".into(),
                cwd.clone(),
                OpenOptions {
                    override_provider: override_provider.map(str::to_owned),
                    override_model: override_model.map(str::to_owned),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(events.iter().any(|e| matches!(e, ServerEvent::SessionOpened { provider, model, .. } if provider.as_deref() == Some(expected_provider) && model.as_deref() == Some(expected_model))));
        let saved = app.store.load(&id).await.unwrap();
        assert_eq!(
            (saved.provider_name.as_str(), saved.model_name.as_str()),
            (expected_provider, expected_model)
        );
        app.close_session(&id).await.unwrap();
    }
    let fresh = app
        .open_session(None, "anthropic".into(), "new-model".into(), cwd)
        .await
        .unwrap();
    assert!(
        fresh
            .iter()
            .any(|e| matches!(e, ServerEvent::SessionOpened { model, .. } if model.as_deref() == Some("new-model")))
    );
}

#[tokio::test]
async fn resume_unavailable_saved_provider_reports_error_without_overwriting_record() {
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
    let app = Arc::new(build_engine(config).unwrap());
    let record = SessionRecord::new("not-installed", "saved-model", &dir.to_string_lossy());
    app.store.save(&record).await.unwrap();
    let error = app
        .open_session(
            Some(record.id.clone()),
            "anthropic".into(),
            "default-model".into(),
            dir.to_string_lossy().into_owned(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not-installed"), "{error}");
    assert_eq!(
        app.store.load(&record.id).await.unwrap().model_name,
        "saved-model"
    );
}

fn titled_session(cwd: &str, first: &str, reply: &str) -> SessionRecord {
    let mut s = SessionRecord::new("anthropic", "claude-sonnet-4-5", cwd);
    s.messages
        .push(rb_schema::transcript::TranscriptMessage::user_text(first));
    s.messages
        .push(rb_schema::transcript::TranscriptMessage::assistant_text(
            reply,
        ));
    s
}

#[tokio::test]
async fn list_sessions_carries_title_and_preview_and_hides_child_and_empty_sessions() {
    let app = build_engine(fake_config()).expect("build_engine");
    let lead = titled_session(
        "/work/a",
        "Fix the parser\nsecond line",
        "Done, see parse.rs",
    );
    let mut child = titled_session("/work/a", "sub task", "sub result");
    child.parent_id = Some(lead.id.clone());
    let elsewhere = titled_session("/work/b", "Other project", "ok");
    let empty = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/work/a");
    for s in [&lead, &child, &elsewhere, &empty] {
        app.store.save(s).await.unwrap();
    }

    let all = app.list_sessions(&SessionFilter::default()).await.unwrap();
    assert_eq!(
        all.len(),
        2,
        "the child agent session and the empty one are hidden"
    );
    let summary = all.iter().find(|s| s.id == lead.id).unwrap();
    assert_eq!(summary.title, None);
    assert_eq!(summary.first_prompt, "Fix the parser second line");
    assert_eq!(summary.preview, "Done, see parse.rs");
    assert_eq!(summary.message_count, 2);

    let here = app
        .list_sessions(&SessionFilter {
            directory: Some("/work/a".to_string()),
            ..SessionFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(here.len(), 1);
    assert_eq!(here[0].id, lead.id);
    app.rename_session(&empty.id, "Important session")
        .await
        .unwrap();
    let named = app.list_sessions(&SessionFilter::default()).await.unwrap();
    assert!(
        named
            .iter()
            .any(|s| s.id == empty.id && s.title == Some(SessionTitle::user("Important session")))
    );
}

#[tokio::test]
async fn list_sessions_filters_by_text_and_by_the_updated_range() {
    let app = build_engine(fake_config()).expect("build_engine");
    let mut parser = titled_session("/work/a", "Fix the parser", "ok");
    parser.updated_at = 1_000;
    let mut cache = titled_session("/work/a", "Explain the cache", "LRU");
    cache.updated_at = 2_000;
    let mut other = titled_session("/work/b", "Tune the parser benchmark", "ok");
    other.updated_at = 3_000;
    for s in [&parser, &cache, &other] {
        app.store.save(s).await.unwrap();
    }
    // A name the user gave is searched as well as the first prompt.
    app.rename_session(&cache.id, "Cache walkthrough")
        .await
        .unwrap();

    let ids = |filter: SessionFilter| {
        let app = &app;
        async move {
            app.list_sessions(&filter)
                .await
                .unwrap()
                .into_iter()
                .map(|s| s.id)
                .collect::<Vec<_>>()
        }
    };
    let text = |words: &str| SessionFilter {
        text: Some(words.to_string()),
        ..SessionFilter::default()
    };
    assert_eq!(
        ids(text("PARSER")).await,
        vec![other.id.clone(), parser.id.clone()]
    );
    assert_eq!(ids(text("walkthrough")).await, vec![cache.id.clone()]);
    assert_eq!(ids(text("explain")).await, vec![cache.id.clone()]);
    assert_eq!(ids(text("parser benchmark")).await, vec![other.id.clone()]);
    assert!(ids(text("nothing here")).await.is_empty());
    assert_eq!(
        ids(SessionFilter {
            updated_from: Some(1_500),
            updated_to: Some(2_500),
            ..SessionFilter::default()
        })
        .await,
        vec![cache.id.clone()]
    );
    assert_eq!(
        ids(SessionFilter {
            directory: Some("/work/a".to_string()),
            text: Some("parser".to_string()),
            updated_from: Some(500),
            updated_to: None,
        })
        .await,
        vec![parser.id.clone()]
    );
}

#[tokio::test]
async fn the_directory_filter_resolves_the_clients_path_like_open_session_does() {
    let app = build_engine(fake_config()).expect("build_engine");
    let root = tempfile::tempdir().unwrap();
    let real = std::fs::canonicalize(root.path()).unwrap().join("proj");
    std::fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(&real, real.parent().unwrap().join("link")).unwrap();
    let session = titled_session(&real.to_string_lossy(), "Fix the parser", "ok");
    app.store.save(&session).await.unwrap();

    for spelled in [
        real.parent().unwrap().join("proj/../proj"),
        real.parent().unwrap().join("link"),
        real.clone(),
    ] {
        let found = app
            .list_sessions(&SessionFilter {
                directory: Some(spelled.to_string_lossy().into_owned()),
                ..SessionFilter::default()
            })
            .await
            .unwrap();
        assert_eq!(
            found.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec![session.id.as_str()],
            "{}",
            spelled.display()
        );
    }
}

#[tokio::test]
async fn export_session_writes_json_lines_when_asked() {
    let app = build_engine(fake_config()).expect("build_engine");
    let cwd = tempfile::tempdir().unwrap();
    let s = titled_session(&cwd.path().to_string_lossy(), "Explain the cache", "LRU.");
    app.store.save(&s).await.unwrap();
    app.rename_session(&s.id, "Cache notes").await.unwrap();

    let events = app
        .export_session(&s.id, Some("out/chat.jsonl"), ExportFormat::Jsonl)
        .await
        .unwrap();
    let [ServerEvent::SessionExported { path, .. }] = &events[..] else {
        panic!("unexpected events: {events:?}");
    };
    assert_eq!(path, &cwd.path().join("out/chat.jsonl").to_string_lossy());
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3, "the session line and two messages");
    assert_eq!(lines[0]["session"]["id"], s.id.as_str());
    assert_eq!(lines[0]["session"]["title"]["text"], "Cache notes");
    assert_eq!(lines[0]["session"]["title"]["source"], "user");
    assert_eq!(lines[2]["message"]["content"][0]["text"], "LRU.");
}

#[tokio::test]
async fn rename_session_replies_and_shows_in_the_list() {
    let app = build_engine(fake_config()).expect("build_engine");
    let s = titled_session("/work", "hello", "hi");
    app.store.save(&s).await.unwrap();

    let events = app
        .rename_session(&s.id, "  Release   prep ")
        .await
        .unwrap();
    match &events[..] {
        [ServerEvent::SessionRenamed { session_id, title }] => {
            assert_eq!(session_id, &s.id);
            assert_eq!(title, "Release prep");
        }
        other => panic!("unexpected events: {other:?}"),
    }
    let list = app.list_sessions(&SessionFilter::default()).await.unwrap();
    assert_eq!(list[0].title, Some(SessionTitle::user("Release prep")));

    assert!(app.rename_session(&s.id, "   ").await.is_err());
    assert!(
        app.rename_session(&s.id, &uuid::Uuid::new_v4().to_string())
            .await
            .is_err()
    );
    assert!(app.rename_session("no-such-session", "x").await.is_err());
}

#[tokio::test]
async fn rename_works_while_a_turn_holds_the_session() {
    let app = build_engine(fake_config()).expect("build_engine");
    let s = titled_session("/work", "hello", "hi");
    app.store.save(&s).await.unwrap();
    app.insert_session_for_test(s.clone()).await;
    let handle = app.get_session(&s.id).await.unwrap();
    let _turn_holds_it = handle.lock().await;

    let events = tokio::time::timeout(Duration::from_secs(2), app.rename_session(&s.id, "Named"))
        .await
        .expect("rename must not wait for the session lock")
        .unwrap();
    assert!(matches!(&events[..], [ServerEvent::SessionRenamed { .. }]));
}

#[tokio::test]
async fn export_session_writes_markdown_next_to_the_session() {
    let app = build_engine(fake_config()).expect("build_engine");
    let cwd = tempfile::tempdir().unwrap();
    let s = titled_session(
        &cwd.path().to_string_lossy(),
        "Explain the cache",
        "It is LRU.",
    );
    app.store.save(&s).await.unwrap();

    let events = app
        .export_session(&s.id, Some("out/chat.md"), ExportFormat::Markdown)
        .await
        .unwrap();
    let path = match &events[..] {
        [ServerEvent::SessionExported { path, .. }] => path.clone(),
        other => panic!("unexpected events: {other:?}"),
    };
    assert_eq!(path, cwd.path().join("out/chat.md").to_string_lossy());
    let md = std::fs::read_to_string(&path).unwrap();
    assert!(md.contains("# Explain the cache"), "{md}");
    assert!(md.contains("## Assistant\n\nIt is LRU."), "{md}");

    assert!(
        app.export_session("no-such-session", None, ExportFormat::Markdown)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn export_session_without_a_path_writes_under_the_data_dir() {
    let config = fake_config();
    let data_dir = config.paths.data_dir.clone();
    let app = build_engine(config).expect("build_engine");
    let cwd = tempfile::tempdir().unwrap();
    let s = titled_session(&cwd.path().to_string_lossy(), "Explain the cache", "LRU.");
    app.store.save(&s).await.unwrap();

    let events = app
        .export_session(&s.id, None, ExportFormat::Markdown)
        .await
        .unwrap();
    let path = match &events[..] {
        [ServerEvent::SessionExported { path, .. }] => std::path::PathBuf::from(path),
        other => panic!("unexpected events: {other:?}"),
    };
    assert!(path.is_absolute(), "{path:?}");
    assert_eq!(path.parent().unwrap(), data_dir.join("exports"));
    assert!(path.exists());
    assert_eq!(
        std::fs::read_dir(cwd.path()).unwrap().count(),
        0,
        "the working directory must stay clean"
    );
}

#[tokio::test]
async fn delete_session_removes_files_and_closes_an_open_session() {
    let app = build_engine(fake_config()).expect("build_engine");
    let s = titled_session("/work", "hello", "hi");
    let id = s.id.clone();
    app.store.save(&s).await.unwrap();
    app.insert_session_for_test(s).await;
    app.insert_bus_for_test(&id, Arc::new(SessionBus::new(&id)))
        .await;
    let spill = app.store.tool_output_dir(&id);
    std::fs::create_dir_all(&spill).unwrap();
    std::fs::write(spill.join("out.txt"), "big output").unwrap();

    let events = app.delete_session(&id).await.unwrap();

    assert!(
        matches!(&events[..], [ServerEvent::SessionDeleted { session_id }] if session_id == &id)
    );
    assert!(app.get_session(&id).await.is_none(), "closed");
    assert!(app.get_bus(&id).await.is_none());
    assert!(!app.store.exists(&id).await);
    assert!(!spill.exists(), "spilled tool output goes with the session");
    assert!(
        app.list_sessions(&SessionFilter::default())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn delete_session_refuses_while_a_turn_runs() {
    let app = build_engine(fake_config()).expect("build_engine");
    let s = titled_session("/work", "hello", "hi");
    let id = s.id.clone();
    app.store.save(&s).await.unwrap();
    app.insert_session_for_test(s).await;
    app.hold_turn_for_test(&id.clone(), CancellationToken::new());

    let err = app.delete_session(&id).await.unwrap_err();
    assert!(err.to_string().contains("turn is running"), "{err}");
    assert!(app.store.exists(&id).await, "nothing was deleted");
    assert!(app.get_session(&id).await.is_some());
}

#[tokio::test]
async fn delete_session_rejects_ids_that_are_not_file_names() {
    let app = build_engine(fake_config()).expect("build_engine");
    assert!(app.delete_session("../sessions").await.is_err());
    assert!(app.delete_session("").await.is_err());
    assert!(app.delete_session("never-existed").await.is_err());
}

#[tokio::test]
async fn a_deleted_session_does_not_come_back_on_the_next_listing() {
    let app = build_engine(fake_config()).expect("build_engine");
    let keep = titled_session("/work", "keep me", "ok");
    let gone = titled_session("/work", "delete me", "ok");
    app.store.save(&keep).await.unwrap();
    app.store.save(&gone).await.unwrap();
    app.delete_session(&gone.id).await.unwrap();

    let list = app.list_sessions(&SessionFilter::default()).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, keep.id);
}

fn project_with_config() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join(".git")).unwrap();
    std::fs::create_dir_all(project.path().join(".rustbucket")).unwrap();
    std::fs::write(
        project.path().join(".rustbucket/init.lua"),
        "-- project config\n",
    )
    .unwrap();
    project
}

async fn resume_from(app: &Arc<Engine>, id: &str, client_cwd: &str) -> Vec<String> {
    let events = app
        .open_session(
            Some(id.to_string()),
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            client_cwd.to_string(),
        )
        .await
        .expect("open_session");
    events
        .into_iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { config_paths, .. } => Some(config_paths),
            _ => None,
        })
        .expect("SessionOpened")
}

/// A project's `init.lua` runs only once the user trusts it. Until then the
/// session names the file and says how to trust it, and `/trust` loads it.
#[tokio::test]
async fn an_untrusted_project_config_is_named_until_trusted() {
    let (_dir, config) = held_config();
    let app = Arc::new(build_engine(config).expect("build_engine"));
    let project = project_with_config();
    let cwd = project.path().to_string_lossy().into_owned();
    let project_init = project
        .path()
        .join(".rustbucket/init.lua")
        .to_string_lossy()
        .into_owned();

    let events = app
        .open_session(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            cwd,
        )
        .await
        .expect("open_session");
    let (id, paths) = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened {
                session_id,
                config_paths,
                ..
            } => Some((session_id.clone(), config_paths.clone())),
            _ => None,
        })
        .expect("SessionOpened");
    assert!(!paths.contains(&project_init), "{paths:?}");
    let asked: Vec<rb_schema::question::Question> = events
        .iter()
        .filter_map(|e| match e {
            ServerEvent::Question { question } => Some(question.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(asked.len(), 1, "{events:?}");
    assert_eq!(asked[0].kind, rb_schema::question::QuestionKind::Trust);
    assert!(
        asked[0].body.contains(".rustbucket/init.lua"),
        "{}",
        asked[0].body
    );
    assert!(asked[0].option("trust").is_some());

    let events = app.trust_project(&id).await.expect("trust_project");
    match &events[0] {
        ServerEvent::PermissionsReloaded { config_paths, .. } => {
            assert!(config_paths.contains(&project_init), "{config_paths:?}")
        }
        other => panic!("expected PermissionsReloaded, got {other:?}"),
    }
}

/// The picker lists every project's sessions. Resuming one from another
/// directory has to bring up its own project's config, not the client's.
#[tokio::test]
async fn a_resumed_session_uses_its_own_projects_config() {
    let (_dir, config) = held_config();
    let app = Arc::new(build_engine(config).expect("build_engine"));
    let project = project_with_config();
    crate::testing::trust_project(&app.paths, project.path());
    let elsewhere = tempfile::tempdir().unwrap();
    let s = titled_session(&project.path().to_string_lossy(), "hello", "hi");
    app.store.save(&s).await.unwrap();

    let paths = resume_from(&app, &s.id, &elsewhere.path().to_string_lossy()).await;

    let project_init = project
        .path()
        .join(".rustbucket/init.lua")
        .to_string_lossy()
        .into_owned();
    assert!(
        paths
            .iter()
            .any(|p| p.ends_with(".rustbucket/init.lua")
                && p.contains(project.path().to_str().unwrap())),
        "expected {project_init} in {paths:?}"
    );
}

#[tokio::test]
async fn a_session_whose_directory_is_gone_resumes_in_the_clients_directory() {
    let (_dir, config) = held_config();
    let app = Arc::new(build_engine(config).expect("build_engine"));
    let gone = tempfile::tempdir().unwrap();
    let gone_path = gone.path().to_string_lossy().into_owned();
    let s = titled_session(&gone_path, "hello", "hi");
    app.store.save(&s).await.unwrap();
    drop(gone);
    let client = project_with_config();
    crate::testing::trust_project(&app.paths, client.path());

    let paths = resume_from(&app, &s.id, &client.path().to_string_lossy()).await;

    assert!(
        paths
            .iter()
            .any(|p| p.contains(client.path().to_str().unwrap())),
        "the client's project config stands in: {paths:?}"
    );
}

#[tokio::test]
async fn delete_session_takes_the_agents_it_spawned_along() {
    let app = build_engine(fake_config()).expect("build_engine");
    let lead = titled_session("/work", "lead task", "ok");
    let mut child = titled_session("/work", "sub task", "ok");
    child.parent_id = Some(lead.id.clone());
    let mut grandchild = titled_session("/work", "sub sub task", "ok");
    grandchild.parent_id = Some(child.id.clone());
    let other = titled_session("/work", "unrelated", "ok");
    for s in [&lead, &child, &grandchild, &other] {
        app.store.save(s).await.unwrap();
    }
    // The child is open in this daemon, as a spawned agent stays until exit.
    app.insert_session_for_test(child.clone()).await;
    let spill = app.store.tool_output_dir(&child.id);
    std::fs::create_dir_all(&spill).unwrap();

    app.delete_session(&lead.id).await.unwrap();

    for gone in [&lead, &child, &grandchild] {
        assert!(!app.store.exists(&gone.id).await, "{} remains", gone.id);
    }
    assert!(app.store.exists(&other.id).await);
    assert!(app.get_session(&child.id).await.is_none(), "closed");
    assert!(!spill.exists());
}

#[tokio::test]
async fn delete_session_is_refused_while_a_spawned_agent_runs() {
    let app = build_engine(fake_config()).expect("build_engine");
    let lead = titled_session("/work", "lead task", "ok");
    let mut child = titled_session("/work", "sub task", "ok");
    child.parent_id = Some(lead.id.clone());
    app.store.save(&lead).await.unwrap();
    app.store.save(&child).await.unwrap();
    app.hold_turn_for_test(&child.id.clone(), CancellationToken::new());

    assert!(app.delete_session(&lead.id).await.is_err());
    assert!(app.store.exists(&lead.id).await);
    assert!(app.store.exists(&child.id).await);
}

/// A host builds the engine from its own paths and settings, with no
/// `AppConfig` and no environment. The engine writes where the paths say:
/// the session log in `sessions_dir`, an export with no path in
/// `exports_dir`.
#[tokio::test]
async fn an_engine_built_from_paths_and_settings_writes_where_they_say() {
    use crate::config::{Paths, Settings, providers::ProviderId};
    let tmp = tempfile::tempdir().unwrap();
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("init.lua"),
        "rb.providers.register(\"anthropic\")\n",
    )
    .unwrap();
    let paths = Paths {
        sessions_dir: tmp.path().join("elsewhere/logs-of-sessions"),
        exports_dir: tmp.path().join("elsewhere/exports"),
        ..Paths::new(tmp.path().join("data"), config_dir)
    };
    let settings = Settings {
        provider: ProviderId::Anthropic,
        model: "claude-sonnet-4-5".to_string(),
        models_fetch_enabled: false,
        ..Settings::default()
    };
    crate::testing::store_env_key(&paths, "ANTHROPIC_API_KEY", "test-key");
    let app = Arc::new(
        Engine::builder(paths.clone(), settings)
            .bundled_plugins(crate::testing::bundled_plugins())
            .build()
            .expect("build"),
    );

    let events = app
        .open_session(
            None,
            "anthropic".into(),
            "claude-sonnet-4-5".into(),
            tmp.path().to_string_lossy().to_string(),
        )
        .await
        .expect("open_session");
    let id = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened");
    let log = app.store.log_path(&id);
    assert!(log.exists(), "the log is in the sessions dir");
    assert!(log.starts_with(&paths.sessions_dir), "{log:?}");

    let events = app
        .export_session(&id, None, ExportFormat::Markdown)
        .await
        .expect("export");
    let [ServerEvent::SessionExported { path, .. }] = events.as_slice() else {
        panic!("expected SessionExported, got {events:?}");
    };
    assert!(
        std::path::Path::new(path).starts_with(&paths.exports_dir),
        "{path}"
    );
}

/// The `seq` of a session's events keeps rising across a close and reopen,
/// and across a daemon restart: each opening of the stream counts in the
/// record, and is the high part of every `seq`.
#[tokio::test]
async fn event_seq_rises_across_a_reopen_and_a_daemon_restart() {
    let (_dir, config) = held_config();
    let cwd = config.paths.data_dir.to_string_lossy().to_string();

    async fn open(app: &Arc<Engine>, resume: Option<String>, cwd: &str) -> String {
        app.open_session(
            resume,
            "anthropic".into(),
            "claude-sonnet-4-5".into(),
            cwd.into(),
        )
        .await
        .expect("open_session")
        .into_iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
            _ => None,
        })
        .expect("SessionOpened")
    }
    /// The seqs of two events sent on the session's bus.
    async fn two_seqs(app: &Engine, id: &str) -> Vec<u64> {
        let bus = app.get_bus(id).await.expect("live bus");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bus.attach(tx);
        for n in 0..2 {
            bus.send(ServerEvent::Info {
                message: format!("event {n}"),
            });
        }
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|message| match message.as_ref() {
                rb_ipc::ServerMessage::Event(event) => Some(event.seq),
                _ => None,
            })
            .collect()
    }

    let app = Arc::new(build_engine(config.clone()).expect("build_engine"));
    let id = open(&app, None, &cwd).await;
    let first = two_seqs(&app, &id).await;
    assert!(first[0] < first[1], "{first:?}");

    // Reopened in the same daemon.
    app.close_session(&id).await.expect("close");
    open(&app, Some(id.clone()), &cwd).await;
    let reopened = two_seqs(&app, &id).await;
    assert!(reopened[0] > first[1], "{first:?} then {reopened:?}");

    // A new daemon over the same data. The session is closed first: with the
    // session left open after this close and reopen, the session's VM thread
    // was seen alive after the engine was gone in about one run in six under
    // load, and the store handle it holds never drained.
    app.close_session(&id).await.expect("close");
    restart_daemon(app).await;
    let app = Arc::new(build_engine(config).expect("build_engine"));
    open(&app, Some(id.clone()), &cwd).await;
    let restarted = two_seqs(&app, &id).await;
    assert!(
        restarted[0] > reopened[1],
        "{reopened:?} then {restarted:?}"
    );
}

/// A resume reads the session's log once: the mode the open checks last
/// comes from what the store tracks, not from a second replay of the log.
#[tokio::test]
async fn a_resume_reads_the_log_once() {
    #[derive(Default)]
    struct Reads(std::sync::atomic::AtomicUsize);
    impl rb_agent::session::store::ReadProbe for Reads {
        fn log_opened(&self, _path: &std::path::Path) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let (_dir, config) = held_config();
    let cwd = config.paths.data_dir.to_string_lossy().to_string();
    let app = Arc::new(build_engine(config.clone()).expect("build_engine"));
    let id = app
        .open_session(
            None,
            "anthropic".into(),
            "claude-sonnet-4-5".into(),
            cwd.clone(),
        )
        .await
        .expect("open_session")
        .into_iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
            _ => None,
        })
        .expect("SessionOpened");
    app.set_permission_mode(&id, "plan".into())
        .await
        .expect("mode");
    restart_daemon(app).await;

    let reads = Arc::new(Reads::default());
    rb_script::script::test_bindings::enable();
    let app = Arc::new(
        Engine::builder(config.paths, config.settings)
            .bundled_plugins(crate::testing::bundled_plugins())
            .store_probe(reads.clone())
            .build()
            .expect("build"),
    );
    let events = app
        .open_session(Some(id.clone()), String::new(), String::new(), cwd)
        .await
        .expect("resume");
    let mode = events.iter().find_map(|e| match e {
        ServerEvent::SessionOpened {
            permission_mode, ..
        } => Some(permission_mode.clone()),
        _ => None,
    });
    assert_eq!(mode.as_deref(), Some("plan"));
    assert_eq!(reads.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

// A session a tool, a hook or a job opens has no self-dev rights: the flag
// gives none, and a resume of a session that holds them is refused without
// touching the record. A grant an old build gave a trusted checkout by
// itself is dropped at any open.
#[tokio::test]
async fn a_daemon_process_opens_no_self_dev_session_and_checkout_grants_go() {
    use rb_schema::session::{SelfDevGrant, SelfDevSource};
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
    let app = Arc::new(build_engine(config).unwrap());
    let cwd = dir.to_string_lossy().into_owned();
    let grant = |granted_by| SelfDevGrant {
        workspace: cwd.clone(),
        granted_by,
        granted_at: 1,
    };
    let open = |id: String, self_dev: bool, from_daemon_process: bool| {
        let app = app.clone();
        let cwd = cwd.clone();
        async move {
            app.open_session_with(
                Some(id.clone()),
                "anthropic".into(),
                "default-model".into(),
                cwd,
                OpenOptions {
                    self_dev,
                    from_daemon_process,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let status = app.status_snapshot(&id).await.unwrap().self_dev;
            let saved = app.store.load(&id).await.unwrap().selfdev;
            app.close_session(&id).await.unwrap();
            (status, saved)
        }
    };

    // A resume of a self-dev session from a daemon process is refused, and
    // the record keeps its grant.
    let mut record = SessionRecord::new("anthropic", "default-model", &cwd);
    record.selfdev = Some(grant(SelfDevSource::Flag));
    app.store.save(&record).await.unwrap();
    for self_dev in [false, true] {
        let error = app
            .open_session_with(
                Some(record.id.clone()),
                "anthropic".into(),
                "default-model".into(),
                cwd.clone(),
                OpenOptions {
                    self_dev,
                    from_daemon_process: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("a process the daemon started cannot resume a self-dev session"),
            "{error}"
        );
        assert_eq!(
            app.store.load(&record.id).await.unwrap().selfdev,
            Some(grant(SelfDevSource::Flag))
        );
    }
    // A session without rights opens from a daemon process, still without.
    let plain = SessionRecord::new("anthropic", "default-model", &cwd);
    app.store.save(&plain).await.unwrap();
    let (status, saved) = open(plain.id.clone(), true, true).await;
    assert!(!status, "a daemon process got self-dev rights");
    assert_eq!(saved, None);

    let mut record = SessionRecord::new("anthropic", "default-model", &cwd);
    record.selfdev = Some(grant(SelfDevSource::TrustedCheckout));
    app.store.save(&record).await.unwrap();
    let (status, saved) = open(record.id.clone(), false, false).await;
    assert!(!status, "a trusted-checkout grant survived an open");
    assert_eq!(saved, None);

    // The owner's flag still grants them.
    let (status, saved) = open(record.id.clone(), true, false).await;
    assert!(status);
    assert_eq!(saved.map(|g| g.granted_by), Some(SelfDevSource::Flag));
}

// A tool, a hook or a job of the daemon never opens a session in the
// dangerous mode, new or resumed, and the record keeps the mode it had.
#[tokio::test]
async fn a_daemon_process_opens_no_dangerous_session() {
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
    let app = Arc::new(build_engine(config).unwrap());
    let cwd = dir.to_string_lossy().into_owned();
    let mut record = SessionRecord::new("anthropic", "default-model", &cwd);
    record.messages.push(TranscriptMessage::user_text("hello"));
    app.store.save(&record).await.unwrap();
    app.store
        .set_permission_mode(&record.id, "plan")
        .await
        .unwrap();
    let open = |resume: Option<String>, from_daemon_process: bool, start: bool| {
        let app = app.clone();
        let cwd = cwd.clone();
        async move {
            app.open_session_with(
                resume,
                "anthropic".into(),
                "default-model".into(),
                cwd,
                OpenOptions {
                    dangerous: start,
                    // The unlock alone is the owner's as well.
                    unlocked: !start,
                    from_daemon_process,
                    ..Default::default()
                },
            )
            .await
        }
    };
    for resume in [None, Some(record.id.clone())] {
        for start in [true, false] {
            let error = open(resume.clone(), true, start)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("the dangerous mode is the owner's to start"),
                "{error}"
            );
        }
    }
    assert!(app.get_runtime(&record.id).await.is_none());
    assert_eq!(
        app.store.saved_mode(&record.id).await.unwrap().as_deref(),
        Some("plan")
    );
    // The owner's own launch still opens it.
    open(Some(record.id.clone()), false, true).await.unwrap();
    assert_eq!(
        app.get_runtime(&record.id)
            .await
            .unwrap()
            .current_mode()
            .await,
        "dangerous"
    );
}
