//! Card answers "for this project" and "for this session", and what
//! `/permissions` lists and prunes of them (`permissions.md`).

use super::*;

/// A directory that is a project of its own: a git work tree.
fn project_dir() -> std::path::PathBuf {
    let dir = std::fs::canonicalize(scratch_dir()).unwrap();
    std::fs::create_dir(dir.join(".git")).unwrap();
    dir
}

fn make_lint(source: AllowSource) -> rb_tools::permissions::PermissionRule {
    PermissionEngine::synthesize_allow_rule(
        &ToolName::Shell,
        &serde_json::json!({ "command": "make lint" }),
        std::path::Path::new("/tmp"),
        source,
        rb_schema::approval::GrantBreadth::Exact,
    )
}

fn commands(engine: &PermissionEngine) -> Vec<String> {
    engine
        .list_standing_allows()
        .into_iter()
        .filter_map(|(_, rule)| rule.matcher.command.and_then(|c| c.raw))
        .collect()
}

async fn session_in(
    app: &Arc<Engine>,
    cwd: Option<&std::path::Path>,
) -> (String, Arc<SessionRuntime>) {
    let mut record = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    record.working_dir = cwd.map(|cwd| cwd.to_string_lossy().into_owned());
    let sid = record.id.clone();
    app.insert_session_for_test(record).await;
    let no_global_init = scratch_dir().join("init.lua");
    let runtime = Arc::new(SessionRuntime::new(&no_global_init, None).expect("runtime"));
    app.sessions
        .insert_runtime(sid.clone(), runtime.clone())
        .await;
    (sid, runtime)
}

fn state(app: &Engine) -> serde_json::Value {
    std::fs::read_to_string(&app.paths.state_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

#[tokio::test]
async fn an_answer_for_the_project_holds_in_that_project_only() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let (one, two) = (project_dir(), project_dir());
    let (sid, _) = session_in(&app, Some(&one)).await;
    app.persist_allow_rule(&sid, &make_lint(AllowSource::Project))
        .await
        .expect("persist");

    let projects = state(&app)["projects"].clone();
    let keys: Vec<&String> = projects.as_object().unwrap().keys().collect();
    assert_eq!(keys, [&one.to_string_lossy().into_owned()], "{projects}");

    let (_, in_one) = session_in(&app, Some(&one)).await;
    app.load_persisted_rules(&in_one.engine, one.to_str().unwrap())
        .await;
    assert_eq!(commands(&in_one.engine), ["make lint"]);
    assert_eq!(
        in_one.engine.list_standing_allows()[0].0,
        AllowSource::Project
    );

    let (_, in_two) = session_in(&app, Some(&two)).await;
    app.load_persisted_rules(&in_two.engine, two.to_str().unwrap())
        .await;
    assert!(commands(&in_two.engine).is_empty(), "another project");
}

#[tokio::test]
async fn a_session_without_a_project_keeps_no_answer_for_good() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let (sid, _) = session_in(&app, None).await;
    assert!(
        app.persist_allow_rule(&sid, &make_lint(AllowSource::Project))
            .await
            .is_err()
    );
    assert!(state(&app).get("projects").is_none(), "{}", state(&app));
    // And its cards do not offer one.
    let grants = PermissionEngine::approval_grants(
        &ToolName::Shell,
        &serde_json::json!({ "command": "make" }),
        std::path::Path::new("."),
        true,
        &[],
        true,
    )
    .unwrap();
    assert_eq!(grants.standing_scopes, [ApprovalScope::Session]);
}

#[tokio::test]
async fn an_old_answer_kept_under_no_project_is_listed_applies_nowhere_and_prunes() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let legacy = make_lint(AllowSource::Project);
    std::fs::create_dir_all(app.paths.state_path.parent().unwrap()).unwrap();
    std::fs::write(
        &app.paths.state_path,
        serde_json::json!({ "projects": { "default": { "permission_rules": [legacy] } } })
            .to_string(),
    )
    .unwrap();
    let project = project_dir();
    let (sid, runtime) = session_in(&app, Some(&project)).await;
    app.load_persisted_rules(&runtime.engine, project.to_str().unwrap())
        .await;
    assert!(commands(&runtime.engine).is_empty(), "it is not applied");

    let view = app.permission_rules(&sid).await.expect("rules");
    let rows = view["rules"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|row| row["source"] == "legacy")
        .unwrap_or_else(|| panic!("no legacy row: {view:#}"));
    assert_eq!(row["origin"], "state (global, legacy; not applied)");
    assert_eq!(row["prunable"], true);
    assert_eq!(
        row["lua"],
        r#"rb.permissions.allow({ tool = "shell", command = { raw = "make lint" } })"#
    );

    assert!(app.prune_permission_rule(&sid, &legacy.id).await.unwrap());
    let rules = &state(&app)["projects"]["default"]["permission_rules"];
    assert_eq!(rules.as_array().map(Vec::len), Some(0), "{rules}");
    let view = app.permission_rules(&sid).await.expect("rules");
    assert!(
        !view["rules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["source"] == "legacy")
    );
    assert!(!app.prune_permission_rule(&sid, &legacy.id).await.unwrap());
}

#[tokio::test]
async fn pruning_drops_a_session_answer_and_a_project_answer_with_its_record() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let project = project_dir();
    let (sid, runtime) = session_in(&app, Some(&project)).await;
    let session = make_lint(AllowSource::Session);
    runtime
        .engine
        .add_standing(AllowSource::Session, session.clone());
    let kept = PermissionEngine::synthesize_allow_rule(
        &ToolName::Shell,
        &serde_json::json!({ "command": "make docs" }),
        &project,
        AllowSource::Project,
        rb_schema::approval::GrantBreadth::Exact,
    );
    runtime
        .engine
        .add_standing(AllowSource::Project, kept.clone());
    app.persist_allow_rule(&sid, &kept).await.expect("persist");

    let view = app.permission_rules(&sid).await.expect("rules");
    let sources: Vec<&str> = view["rules"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["prunable"] == true)
        .map(|row| row["source"].as_str().unwrap())
        .collect();
    assert_eq!(sources, ["session", "state"]);

    assert!(app.prune_permission_rule(&sid, &session.id).await.unwrap());
    assert!(app.prune_permission_rule(&sid, &kept.id).await.unwrap());
    assert!(runtime.engine.list_standing_allows().is_empty());
    let rules = &state(&app)["projects"][project.to_str().unwrap()]["permission_rules"];
    assert_eq!(rules.as_array().map(Vec::len), Some(0), "{rules}");
    // A rule of the mode is not a card answer.
    assert!(
        !app.prune_permission_rule(&sid, "rule.ask-shell")
            .await
            .unwrap()
    );
}

fn pending(session_id: &str, standing: bool) -> PendingApproval {
    PendingApproval {
        session_id: session_id.to_string(),
        standing,
        tool_use_id: "t1".to_string(),
        tool_name: "shell".to_string(),
        args: serde_json::json!({ "command": "make lint" }),
        tool_asked: true,
        scope: Vec::new(),
        settled: Vec::new(),
        turn: None,
    }
}

// Regression: the project of an answer was read from the session record with
// try_lock, which failed while a turn held it; it is the project of the
// directory the call ran in.
#[tokio::test]
async fn an_answer_for_the_project_keeps_to_the_directory_the_call_ran_in() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let (one, two) = (project_dir(), project_dir());
    let (sid, runtime) = session_in(&app, Some(&one)).await;
    let session = app.get_session(&sid).await.expect("session");
    let (sink, _events) = tokio::sync::mpsc::unbounded_channel();
    // The record stays locked, as a turn would hold it.
    let _held = session.lock().await;
    app.apply_answers(
        &sid,
        &session,
        &runtime.engine,
        &[(
            pending(&sid, true),
            ApprovalScope::Project,
            rb_ipc::GrantBreadth::Exact,
        )],
        &two,
        &sink,
    )
    .await;
    let projects = state(&app)["projects"].clone();
    let keys: Vec<&String> = projects.as_object().unwrap().keys().collect();
    assert_eq!(keys, [&two.to_string_lossy().into_owned()], "{projects}");
    assert_eq!(commands(&runtime.engine), ["make lint"]);
}

// Regression: an answer to a card that a rule of the config asked became a
// standing allow, though no such answer settles that ask.
#[tokio::test]
async fn an_answer_to_an_ask_no_answer_settles_approves_the_call_alone() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let one = project_dir();
    let (sid, runtime) = session_in(&app, Some(&one)).await;
    let session = app.get_session(&sid).await.expect("session");
    let (sink, _events) = tokio::sync::mpsc::unbounded_channel();
    app.apply_answers(
        &sid,
        &session,
        &runtime.engine,
        &[(
            pending(&sid, false),
            ApprovalScope::Project,
            rb_ipc::GrantBreadth::Exact,
        )],
        &one,
        &sink,
    )
    .await;
    assert!(runtime.engine.list_standing_allows().is_empty());
    assert!(state(&app).get("projects").is_none(), "{}", state(&app));
}
