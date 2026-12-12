//! Closing a session and reloading its permissions.

use super::*;

/// Rules the one-time move kept under the hash of an unknown directory join
/// the project of the first session opened in that directory.
#[tokio::test]
async fn the_first_session_in_a_directory_claims_the_rules_that_waited_for_it() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let no_global_init = scratch_dir().join("init.lua");
    let runtime = SessionRuntime::new(&no_global_init, None).expect("runtime");
    let cwd = "/work/never-seen";
    let rule = PermissionEngine::synthesize_allow_rule(
        &ToolName::Shell,
        &serde_json::json!({ "command": "make lint" }),
        std::path::Path::new(cwd),
        AllowSource::Project,
        rb_schema::approval::GrantBreadth::Exact,
    );
    let waiting = format!(
        "unknown:{}",
        crate::config::migrate::legacy_approval_hash(cwd)
    );
    let state = serde_json::json!({
        "projects": { waiting.clone(): { "permission_rules": [rule] } }
    });
    std::fs::write(&app.paths.state_path, state.to_string()).unwrap();

    app.load_persisted_rules(&runtime.engine, cwd).await;

    let commands: Vec<_> = runtime
        .engine
        .list_standing_allows()
        .into_iter()
        .filter_map(|(_, rule)| rule.matcher.command.and_then(|c| c.raw))
        .collect();
    assert_eq!(commands, ["make lint"]);
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&app.paths.state_path).unwrap()).unwrap();
    assert!(after["projects"].get(&waiting).is_none(), "{after}");
    assert_eq!(
        after["projects"][cwd]["permission_rules"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{after}"
    );
}

/// close_session must sweep all session-scoped runtime state: async
/// spawns (keyed by spawn_id but scoped via parent_session_id), teams,
/// and per-team mailboxes. State belonging to a *different* session must
/// survive untouched. Regression test for the leak where close_session
/// only cleaned sessions/runtimes/buses/pending_approvals.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_session_sweeps_spawns_teams_and_mailboxes() {
    use crate::teams::{
        RuntimeTeam, RuntimeTeamMember, TeamMemberStatus, TeamMessage, TeamMessageKind,
        TeamRecipient, TeamSender,
    };
    use rb_agent::agents::TeamPolicy;
    use std::collections::BTreeMap;

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));

    let target = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let survivor = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let target_id = target.id.clone();
    let survivor_id = survivor.id.clone();
    app.insert_session_for_test(target).await;
    app.insert_session_for_test(survivor).await;

    // Helper: build a single-member team owned by `session_id`.
    let make_team = |team_id: &str, session_id: &str| {
        let mut members = BTreeMap::new();
        members.insert(
            "m".to_string(),
            RuntimeTeamMember {
                name: "m".to_string(),
                agent: "explore".to_string(),
                status: TeamMemberStatus::Idle,
            },
        );
        RuntimeTeam {
            id: team_id.to_string(),
            name: team_id.to_string(),
            session_id: session_id.to_string(),
            lead: None,
            members,
            policy: TeamPolicy::default(),
        }
    };
    let make_message = |team_id: &str| TeamMessage {
        id: format!("msg-{team_id}"),
        team_id: team_id.to_string(),
        from: TeamSender::System,
        to: TeamRecipient::Broadcast,
        kind: TeamMessageKind::Status,
        body: "hi".to_string(),
        refs: vec![],
        created_at: 0,
        requires_ack: false,
    };

    // Seed teams + mailboxes for both sessions.
    {
        let mut teams = app.team_runtime.teams.write().await;
        teams.create(make_team("team-target", &target_id)).unwrap();
        teams
            .create(make_team("team-survivor", &survivor_id))
            .unwrap();
        let mut mailboxes = app.team_runtime.mailboxes.write().await;
        mailboxes
            .deliver(&teams, make_message("team-target"))
            .unwrap();
        mailboxes
            .deliver(&teams, make_message("team-survivor"))
            .unwrap();
    }

    // A background spawn for each session.
    let target_run = CancellationToken::new();
    let survivor_run = CancellationToken::new();
    app.spawns.register(
        "spawn-target",
        &target_id,
        &target_id,
        "explore",
        "Explore task",
        true,
        target_run.clone(),
        Default::default(),
    );
    app.spawns.register(
        "spawn-survivor",
        &survivor_id,
        &survivor_id,
        "explore",
        "Explore task",
        true,
        survivor_run.clone(),
        Default::default(),
    );

    app.close_session(&target_id).await.expect("close_session");

    // Target's state is gone.
    assert!(
        app.team_runtime
            .teams
            .read()
            .await
            .list_for_session(&target_id)
            .is_empty(),
        "closed session's teams should be removed"
    );
    assert!(
        app.team_runtime
            .mailboxes
            .read()
            .await
            .log_for("team-target")
            .is_none(),
        "closed session's mailbox log should be removed"
    );
    assert!(
        app.spawns.view("spawn-target").is_none(),
        "closed session's async spawn should be removed"
    );
    assert!(
        target_run.is_cancelled(),
        "closed session's async spawn should be stopped"
    );

    // Survivor's state is untouched.
    assert_eq!(
        app.team_runtime
            .mailboxes
            .read()
            .await
            .log_for("team-survivor")
            .map(|l| l.len()),
        Some(1),
        "other session's mailbox must survive"
    );
    assert_eq!(
        app.team_runtime
            .teams
            .read()
            .await
            .list_for_session(&survivor_id)
            .len(),
        1,
        "other session's teams must survive"
    );
    assert!(
        app.spawns.view("spawn-survivor").is_some() && !survivor_run.is_cancelled(),
        "other session's async spawn must survive"
    );
}

/// Closing a session must notify each attached client exactly once.
///
/// Regression: `close_session` used to BOTH broadcast `SessionClosed` on
/// the bus (reaching the requester's connection) AND return it in the
/// event vec (which the dispatcher also pushes onto the requester's
/// connection), so an attached requester received it twice. The fix
/// drops the returned event and relies solely on the bus fan-out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_session_notifies_attached_client_exactly_once() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));

    let s = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let session_id = s.id.clone();
    app.insert_session_for_test(s).await;
    app.sessions
        .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
        .await;

    // Attach a client to the bus, exactly as the server does for the
    // requesting connection.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let _ = app
        .attach_writer(&session_id, tx.clone())
        .await
        .expect("attach");

    let returned = app.close_session(&session_id).await.expect("close_session");

    // The returned vec must NOT carry SessionClosed — otherwise the
    // dispatcher would deliver a duplicate to the already-notified
    // requester.
    assert!(
        !returned
            .iter()
            .any(|e| matches!(e, ServerEvent::SessionClosed { .. })),
        "close_session must not return SessionClosed (the bus broadcasts it)"
    );

    // Faithfully replay the server dispatch: returned events are pushed
    // onto the requester's connection (the same channel attached to the
    // bus).
    let _ = tx.send(Arc::new(rb_ipc::ServerMessage::Reply {
        id: 1,
        events: returned,
    }));

    // Drain the connection and count SessionClosed deliveries.
    let mut closed = 0;
    while let Ok(message) = rx.try_recv() {
        closed += message
            .to_server_events()
            .iter()
            .filter(|e| matches!(e, ServerEvent::SessionClosed { .. }))
            .count();
    }
    assert_eq!(closed, 1, "attached requester must see SessionClosed once");

    // The bus must be gone after close.
    assert!(app.get_bus(&session_id).await.is_none(), "bus removed");
}

/// Regression: `reload_permissions` must read the session's `working_dir`
/// with a short-lived `.lock().await`, not `try_lock().ok()`. A momentary
/// contention on the session mutex (e.g. a concurrent transcript append)
/// previously made `try_lock` fail, yielding `cwd = None` and silently
/// dropping the project-level `.rustbucket/init.lua` from the rebuilt runtime.
/// Here we hold the session lock while reload runs: the awaited lock must
/// wait for us to release it and then still discover the project config.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_permissions_waits_for_contended_session_lock_and_keeps_project_config() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));

    // A project dir with a git boundary (so discovery stops here) and a
    // project-level `.rustbucket/init.lua` that layers onto the global config.
    let project = tempfile::tempdir().expect("tempdir");
    std::fs::write(project.path().join(".git"), "gitdir: x\n").expect("git marker");
    std::fs::create_dir_all(project.path().join(".rustbucket")).expect("rustbucket dir");
    let project_init = project.path().join(".rustbucket").join("init.lua");
    std::fs::write(
        &project_init,
        "rb.permissions.register_mode('project.review', {default='ask', rules={}})\n\
         rb.opt.permissions = {default_mode='plan'}",
    )
    .expect("init.lua");
    crate::testing::trust_project(&app.paths, project.path());

    let cwd = project.path().to_string_lossy().to_string();
    let s = SessionRecord::new("anthropic", "claude-sonnet-4-5", &cwd);
    let sid = s.id.clone();
    app.insert_session_for_test(s).await;
    // `reload_permissions` requires a runtime already in the registry. It
    // runs in `regular` by the user's config, not for want of a reviewer.
    app.sessions
        .insert_runtime(
            sid.clone(),
            Arc::new(SessionRuntime::new(&app.paths.init_lua_path(), None).expect("runtime")),
        )
        .await;

    // Hold the session lock to simulate a concurrent transcript append
    // contending the mutex while reload runs.
    let handle = app.get_session(&sid).await.expect("session");
    let guard = handle.lock().await;

    let app2 = app.clone();
    let sid2 = sid.clone();
    let reload = tokio::spawn(async move { app2.reload_permissions(&sid2).await });

    // With the old `try_lock().ok()` the reload would have already
    // returned (having dropped the project config). The awaited lock must
    // still be pending while we hold the guard.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !reload.is_finished(),
        "reload must wait for the contended session lock, not skip it via try_lock"
    );

    // Release the lock; reload can now read the cwd and discover the
    // project init.lua.
    drop(guard);
    let events = reload.await.expect("join").expect("reload ok");

    let runtime = app.get_runtime(&sid).await.expect("reloaded runtime");
    assert_eq!(
        runtime.mode_now(),
        "regular",
        "saved mode wins over new default"
    );
    assert!(
        runtime.engine.has_mode("project.review"),
        "the project's mode is there after the reload"
    );
    let config_paths = match &events[0] {
        ServerEvent::PermissionsReloaded { config_paths, .. } => config_paths.clone(),
        other => panic!("expected PermissionsReloaded, got {other:?}"),
    };
    let project_init_str = project_init.to_string_lossy().to_string();
    assert!(
        config_paths.contains(&project_init_str),
        "project .rustbucket/init.lua must be loaded after reload despite lock contention; got {config_paths:?}"
    );
}

/// A session's tool state outlives `/reload` and is its own: a reload keeps
/// the read cache and the skills loaded, since the session goes on, and a
/// child agent starts with neither.
#[tokio::test]
async fn reload_keeps_the_tool_state_and_a_child_gets_its_own() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let s = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let sid = s.id.clone();
    app.insert_session_for_test(s).await;
    let no_global_init = scratch_dir().join("init.lua");
    app.sessions
        .insert_runtime(
            sid.clone(),
            Arc::new(SessionRuntime::new(&no_global_init, None).expect("runtime")),
        )
        .await;
    let cache_of = |runtime: &SessionRuntime| {
        runtime
            .tool_state
            .get::<rb_tools::ReadCache>()
            .expect("a read cache")
            .clone()
    };
    let before = cache_of(&app.get_runtime(&sid).await.unwrap());

    app.reload_permissions(&sid).await.expect("reload");

    let runtime = app.get_runtime(&sid).await.unwrap();
    assert!(Arc::ptr_eq(&before, &cache_of(&runtime)));
    let child = runtime.child("regular".to_string());
    assert!(!Arc::ptr_eq(&before, &cache_of(&child)));
}

/// Regression: `/reload` built a fresh engine and dropped every standing
/// allow, so a command the user approved for the session or for the project
/// asked again after a reload.
#[tokio::test]
async fn reload_keeps_session_and_persisted_standing_allows() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let s = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let sid = s.id.clone();
    app.insert_session_for_test(s).await;
    let no_global_init = scratch_dir().join("init.lua");
    let runtime = Arc::new(SessionRuntime::new(&no_global_init, None).expect("runtime"));
    app.sessions
        .insert_runtime(sid.clone(), runtime.clone())
        .await;
    let allow = |command: &str, source| {
        PermissionEngine::synthesize_allow_rule(
            &ToolName::Shell,
            &serde_json::json!({ "command": command }),
            std::path::Path::new("/tmp"),
            source,
            rb_schema::approval::GrantBreadth::Exact,
        )
    };
    runtime
        .engine
        .add_session_rule(allow("make test", AllowSource::Session));
    let persisted = allow("make lint", AllowSource::Project);
    runtime
        .engine
        .add_standing(AllowSource::Project, persisted.clone());
    app.persist_allow_rule(&sid, &persisted)
        .await
        .expect("persist");

    app.reload_permissions(&sid).await.expect("reload");

    let mut kept: Vec<(AllowSource, Option<String>)> = app
        .get_runtime(&sid)
        .await
        .expect("runtime")
        .engine
        .list_standing_allows()
        .into_iter()
        .map(|(source, rule)| (source, rule.matcher.command.and_then(|c| c.raw)))
        .collect();
    kept.sort_by_key(|(source, _)| *source == AllowSource::Session);
    assert_eq!(
        kept,
        vec![
            (AllowSource::Project, Some("make lint".to_string())),
            (AllowSource::Session, Some("make test".to_string())),
        ]
    );
}
