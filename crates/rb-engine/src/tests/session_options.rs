use super::*;
use crate::testing::{FnProvider, TestSession, fake_config, test_session, text, tool_calls};
use rb_schema::hook::{Framing, NoteSpec};

/// Replace the session's runtime with one that also loads `declarations`.
/// The new runtime keeps the mode the session was in: a fresh one opens in
/// `regular`, which asks before every shell call.
pub(super) async fn install(s: &TestSession, declarations: &str) {
    let mode = s
        .app
        .sessions
        .runtime(&s.id)
        .await
        .expect("runtime")
        .mode_now();
    let path = s.app.paths.config_dir.join("session-options.lua");
    std::fs::write(&path, declarations).unwrap();
    let runtime = SessionRuntime::with_hooks(
        &path,
        None,
        |_, _| Vec::new(),
        s.app.exec.clone(),
        crate::testing::unlocked_session_plugins(s.app.paths.skill_roots()),
    )
    .unwrap();
    assert!(
        runtime.config_errors.is_empty(),
        "{:?}",
        runtime.config_errors
    );
    runtime.set_mode(mode).await;
    s.app
        .insert_runtime_for_test(&s.id, Arc::new(runtime))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modular_session_compaction_uses_summary_model_and_preserves_legacy_fields() {
    let (provider, requests) = FnProvider::new(|_, _| text("summary"));
    let mut config = fake_config();
    config.settings.compaction.keep_recent_tokens = 0;
    let s = test_session(config, provider, "regular", "").await;
    install(
        &s,
        "rb.opt.compaction = { enabled = false, model = 'summary-model', threshold = 70 }",
    )
    .await;
    for _ in 0..3 {
        s.send("some history", CancellationToken::new()).await;
    }
    let settings = s
        .app
        .compaction_settings(&s.id, "anthropic", "claude-sonnet-4-5")
        .await;
    assert!(!settings.auto);
    assert_eq!(settings.keep_recent_tokens, 0);
    assert_eq!(settings.threshold, 0.7);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .clone()
        .compact_session(&s.id, None, tx, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        requests.lock().unwrap().last().unwrap().model,
        "summary-model"
    );
    assert!(s.app.settings.read(|s| s.compaction.model.is_none()).await);
    install(
        &s,
        "rb.opt.compaction = { model = 'old' }; rb.opt.compaction = { model = rb.json.null }",
    )
    .await;
    assert!(
        s.app
            .compaction_settings(&s.id, "anthropic", "model")
            .await
            .summary_model
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modular_session_compaction_tuning_reaches_the_settings() {
    let (provider, _requests) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let before = s
        .app
        .compaction_settings(&s.id, "anthropic", "claude-sonnet-4-5")
        .await;
    assert_eq!(before.limits, Default::default());
    install(
        &s,
        // The second patch deep-merges: the first one's fields stay.
        "rb.opt.compaction = { prune_output_chars = 9000, summary_max_tokens = 4000, clear = { enabled = false, protect_tokens = 5000 } }\nrb.opt.compaction = { clear = { min_saved_tokens = 3000 } }",
    )
    .await;
    let limits = s
        .app
        .compaction_settings(&s.id, "anthropic", "claude-sonnet-4-5")
        .await
        .limits;
    assert_eq!(limits.prune_output_chars, 9000);
    assert_eq!(limits.summary_max_tokens, 4000);
    assert!(!limits.clear_enabled);
    assert_eq!(limits.clear_protect_tokens, 5000);
    assert_eq!(limits.clear_min_saved_tokens, 3000);
    assert_eq!(limits.tool_input_chars, 1500);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modular_session_inject_caps_reach_delivery_and_wake_authorization() {
    let (provider, requests) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    install(&s, "rb.opt.inject = { max_note_chars = 2000, max_call_chars = 4000, max_wakes_per_hour = 0, wake_clients = { 'ci' } }").await;
    let outsider = crate::inject::InjectSender {
        client: "stranger".into(),
        owner: false,
    };
    assert!(
        s.app
            .inject(
                &s.id,
                &outsider,
                NoteSpec::new("denied", "wake"),
                true,
                Framing::Reminder
            )
            .await
            .is_err()
    );
    let owner = crate::inject::InjectSender {
        client: "ci".into(),
        owner: false,
    };
    s.app
        .inject(
            &s.id,
            &owner,
            NoteSpec::new("large", "x".repeat(3000)),
            false,
            Framing::Reminder,
        )
        .await
        .unwrap();
    s.app
        .inject(
            &s.id,
            &owner,
            NoteSpec::new("later", "y".repeat(3000)),
            false,
            Framing::Reminder,
        )
        .await
        .unwrap();
    s.send("go", CancellationToken::new()).await;
    let request = requests.lock().unwrap()[0].clone();
    let notes: Vec<_> = request
        .messages
        .iter()
        .filter(|m| m.role == rb_schema::transcript::Role::Note)
        .collect();
    let encoded =
        serde_json::to_string(&notes.iter().map(|m| &m.content).collect::<Vec<_>>()).unwrap();
    assert!(
        !encoded.contains(&"x".repeat(3000)),
        "the actual request must spill oversized notes"
    );
    assert!(
        encoded.contains(&"x".repeat(100)),
        "a preview must still be delivered"
    );
    assert!(
        !encoded.contains(&"y".repeat(100)),
        "the per-request cap defers the second note"
    );
    assert_eq!(s.app.inject_config().settings.max_note_chars, 4000);
    s.app
        .inject(
            &s.id,
            &owner,
            NoteSpec::new("wake", "CI update"),
            true,
            Framing::Reminder,
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "zero wake budget must not call provider"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modular_session_spawn_limits_are_root_scoped_and_reload_preserves_holders() {
    let (provider, _) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    install(&s, "rb.opt.spawn = { max_concurrent = 2, max_depth = 0 }").await;
    assert!(
        !s.app
            .top_level_spawn_context(&s.id)
            .await
            .unwrap()
            .can_spawn()
    );
    let other = SessionRecord::new("anthropic", "claude-sonnet-4-5", &s.work.to_string_lossy());
    let other_id = other.id.clone();
    s.app.insert_session_for_test(other).await;
    install_test_runtime(&s.app, &other_id).await;
    assert_eq!(
        s.app
            .top_level_spawn_context(&other_id)
            .await
            .unwrap()
            .remaining_depth,
        3
    );
    let permits = s.app.refresh_spawn_permits(&s.id).await;
    let first = permits.acquire().await;
    let second = permits.acquire().await;
    let other_permits = s.app.refresh_spawn_permits(&other_id).await;
    let other_active = other_permits.acquire().await;
    std::fs::write(
        s.app.paths.init_lua_path(),
        "rb.opt.spawn = { max_concurrent = 1, max_depth = 1 }",
    )
    .unwrap();
    s.app
        .rebuild_runtime(&s.id, Some(s.work.to_str().unwrap()), true)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(
        &permits,
        &s.app.refresh_spawn_permits(&s.id).await
    ));
    let waiting = permits.acquire();
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    drop(first);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    drop(second);
    let final_permit = waiting.await;
    assert_eq!(
        s.app
            .top_level_spawn_context(&s.id)
            .await
            .unwrap()
            .remaining_depth,
        1
    );
    assert_eq!(
        s.app
            .top_level_spawn_context(&other_id)
            .await
            .unwrap()
            .remaining_depth,
        3
    );
    drop((final_permit, other_active));
}

// An invalid option raises where it is assigned, as any error in the file
// does. The reload applies, as a start would: the file stopped at the line,
// the error is reported, and the option keeps the value it had before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_option_is_reported_and_the_reload_applies() {
    let (provider, _) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let bad_marker = s.work.join("after-the-invalid-line");
    for invalid in [
        "rb.opt.spawn = { max_concurrent = 0 }",
        "rb.opt.compaction = { threshold = 'bad' }",
        "rb.opt.dirs = { add = false }",
        "rb.opt.inject = { max_note_chars = -1 }",
    ] {
        std::fs::write(
            s.app.paths.init_lua_path(),
            format!(
                "rb.providers.register('anthropic')\n{invalid}\nio.open({:?}, 'w'):close()",
                bad_marker.to_string_lossy()
            ),
        )
        .unwrap();
        let before = s.app.get_runtime(&s.id).await.unwrap();
        s.app
            .rebuild_runtime(&s.id, Some(s.work.to_str().unwrap()), true)
            .await
            .unwrap_or_else(|e| panic!("{invalid}: an invalid option must not refuse: {e:#}"));
        let after = s.app.get_runtime(&s.id).await.unwrap();
        assert!(!Arc::ptr_eq(&before, &after), "{invalid}");
        assert!(!after.config_errors.is_empty(), "{invalid}: reported");
        assert!(!bad_marker.exists(), "{invalid}: the file stopped there");
    }
}

// A spec function that fails, or a plugin's script that fails, fails that
// plugin alone: the reload applies and the other plugins load.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_spec_function_or_plugin_script_fails_only_that_plugin() {
    let (provider, _) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let broken = s.app.paths.config_dir.join("plugins/broken");
    std::fs::create_dir_all(broken.join("plugin")).unwrap();
    std::fs::write(
        broken.join("plugin.json"),
        r#"{ "default_enabled": false }"#,
    )
    .unwrap();
    std::fs::write(broken.join("plugin/a.lua"), "error('the script fails')").unwrap();
    for (spec, why) in [
        (
            r#"{ "git", opts = function() error("opts fails") end }"#,
            "opts fails",
        ),
        (
            r#"{ "git", config = function() error("config fails") end }"#,
            "config fails",
        ),
        (
            r#"{ "git", cond = function() error("cond fails") end }"#,
            "cond fails",
        ),
        (r#""broken""#, "the script fails"),
    ] {
        std::fs::write(
            s.app.paths.init_lua_path(),
            format!(
                "rb.providers.register('anthropic')\nrb.plugins.setup({{ spec = {{ {spec} }} }})"
            ),
        )
        .unwrap();
        let before = s.app.get_runtime(&s.id).await.unwrap();
        s.app
            .rebuild_runtime(&s.id, Some(s.work.to_str().unwrap()), true)
            .await
            .unwrap_or_else(|e| panic!("{spec}: a plugin error must not refuse: {e:#}"));
        let after = s.app.get_runtime(&s.id).await.unwrap();
        assert!(!Arc::ptr_eq(&before, &after), "{spec}");
        assert!(after.config_errors.is_empty(), "{spec}");
        let failed: Vec<String> = after
            .plugins
            .set
            .all_diagnostics()
            .into_iter()
            .filter(|d| d.is_error())
            .map(|d| d.message.clone())
            .collect();
        assert!(failed.iter().any(|m| m.contains(why)), "{spec}: {failed:?}");
        assert!(after.engine.has_mode("regular"), "{spec}: the rest loads");
    }
}

// The timers a file makes before it fails still start: the reload applies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_starts_the_timers_of_a_file_that_later_fails() {
    let (provider, _) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let marker = s.work.join("timer-ran");
    let timer = format!(
        "rb.providers.register('anthropic')\nrb.timer.after(1, function() io.open({:?}, 'w'):close() end)",
        marker.to_string_lossy()
    );
    std::fs::write(
        s.app.paths.init_lua_path(),
        format!("{timer}\nerror('reported')"),
    )
    .unwrap();
    s.app
        .rebuild_runtime(&s.id, Some(s.work.to_str().unwrap()), true)
        .await
        .unwrap();
    for _ in 0..200 {
        if marker.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(marker.exists(), "the applied runtime starts its timers");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modular_session_dirs_keep_cli_and_resume_grants() {
    let (provider, _) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let declared = TestDir::new();
    let cli = TestDir::new();
    let init = s.app.paths.init_lua_path();
    let callback = "rb.providers.register('anthropic')";
    std::fs::write(
        &init,
        format!(
            "rb.opt.dirs = {{ add = {{ {:?} }} }}\n{callback}",
            declared.to_string_lossy()
        ),
    )
    .unwrap();
    let events = s
        .app
        .open_session_with(
            None,
            "anthropic".into(),
            "claude-sonnet-4-5".into(),
            s.work.to_string_lossy().into_owned(),
            crate::OpenOptions {
                add_dirs: vec![cli.to_string_lossy().into_owned()],
                ..Default::default()
            },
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
    let roots = s
        .app
        .get_session(&id)
        .await
        .unwrap()
        .lock()
        .await
        .workspace_roots
        .clone();
    assert!(roots.iter().any(|r| r.path == declared.to_string_lossy()));
    assert!(roots.iter().any(|r| r.path == cli.to_string_lossy()));
    s.app.close_session(&id).await.unwrap();
    std::fs::write(&init, format!("rb.opt.dirs = {{ add = {{}} }}\n{callback}")).unwrap();
    s.app
        .open_session_with(
            Some(id.clone()),
            "anthropic".into(),
            "claude-sonnet-4-5".into(),
            s.work.to_string_lossy().into_owned(),
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        s.app
            .get_session(&id)
            .await
            .unwrap()
            .lock()
            .await
            .workspace_roots,
        roots
    );
    s.app.close_session(&id).await.unwrap();
}

fn offered(request: &rb_providers::ProviderRequest) -> Vec<String> {
    request.tools.iter().map(|tool| tool.name.clone()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tools_disabled_by_the_option_are_not_offered_and_their_calls_are_unknown() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "c1",
            "web_fetch",
            serde_json::json!({"url": "https://x.invalid"}),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    install(&s, "rb.opt.tools = { disabled = { 'web_fetch', 'spawn' } }").await;
    s.send("go", CancellationToken::new()).await;
    let names = offered(&requests.lock().unwrap()[0]);
    assert!(!names.contains(&"web_fetch".to_string()), "{names:?}");
    assert!(!names.contains(&"spawn".to_string()), "{names:?}");
    assert!(names.contains(&"read_file".to_string()), "{names:?}");
    assert_eq!(
        s.result_of("c1").await,
        ("unknown tool: web_fetch".to_string(), true)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_search_is_explicit_and_can_still_be_disabled() {
    for (settings, enabled) in [
        ("", false),
        ("rb.opt.tools = { web_search = { enabled = true } }", true),
        (
            "rb.opt.tools = { web_search = { enabled = true }, disabled = { 'web_search' } }",
            false,
        ),
    ] {
        let (provider, requests) = FnProvider::new(|_, _| text("done"));
        let s = test_session(fake_config(), provider, "regular", "").await;
        install(&s, settings).await;
        s.send("go", CancellationToken::new()).await;
        let names = offered(&requests.lock().unwrap()[0]);
        assert_eq!(
            names.contains(&"web_search".to_owned()),
            enabled,
            "{settings}: {names:?}"
        );
        assert!(names.contains(&"web_fetch".to_owned()));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_option_the_tools_are_all_offered() {
    let (provider, requests) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    install(&s, "rb.opt.tools = { max_result_chars = 5000 }").await;
    s.send("go", CancellationToken::new()).await;
    let names = offered(&requests.lock().unwrap()[0]);
    assert!(names.contains(&"web_fetch".to_string()), "{names:?}");
    assert!(names.contains(&"spawn".to_string()), "{names:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_read_file_limits_of_the_option_reach_the_tool() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "read_file", serde_json::json!({"path": "big.txt"}))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let body: String = (1..=300).map(|n| format!("line {n}\n")).collect();
    std::fs::write(s.work.join("big.txt"), body).unwrap();
    install(&s, "rb.opt.tools = { read_file = { max_lines = 60 } }").await;
    s.send("go", CancellationToken::new()).await;
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    assert!(output.contains("60\tline 60\n"), "{output}");
    assert!(!output.contains("61\tline 61"), "{output}");
    assert!(
        output.ends_with("[showing lines 1-60 of 300. Use offset=61 to continue.]"),
        "{output}"
    );
}
