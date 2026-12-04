//! Grants and questions in sessions: what the grants file and a headless
//! run's `--grant` give a plugin (plugins 3.4), and the questions that ask
//! the user for trust and grants (A8).

use super::*;
use crate::config::grants::{GrantRecord, GrantStore};
use rb_ipc::AskAction;
use rb_schema::plugin::{GrantKind, GrantStatus, PluginInfo};
use rb_schema::question::{Question, QuestionKind};
use serde_json::json;
use std::path::{Path, PathBuf};

/// An engine with data and config directories of its own: the grants and
/// trust files are not shared with other tests.
fn engine() -> Arc<Engine> {
    let dir = scratch_dir();
    let config = crate::testing::fake_config_in(&dir, &["anthropic", "zai", "openai-chatgpt"]);
    Arc::new(build_engine(config).expect("engine"))
}

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A session plugin under `parent` that asks for `grants`.
fn plugin(parent: &Path, name: &str, grants: serde_json::Value) -> PathBuf {
    let dir = parent.join(name);
    write(
        &dir,
        "plugin.json",
        &json!({ "name": name, "default_enabled": true, "grants": grants }).to_string(),
    );
    dir
}

pub(super) async fn open(
    app: &Arc<Engine>,
    plugin_dirs: Vec<String>,
    grants: Vec<String>,
) -> (String, Vec<ServerEvent>) {
    let events = app
        .open_session_with(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            scratch_dir().to_string_lossy().into_owned(),
            OpenOptions {
                plugin_dirs,
                grants,
                ..OpenOptions::default()
            },
        )
        .await
        .expect("open_session");
    let id = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened");
    (id, events)
}

async fn info(app: &Arc<Engine>, id: &str, name: &str) -> PluginInfo {
    app.session_plugin_infos(id)
        .await
        .expect("open")
        .into_iter()
        .find(|p| p.name == name)
        .expect(name)
}

fn state_of(info: &PluginInfo, grant: GrantKind) -> GrantStatus {
    info.grants
        .iter()
        .find(|g| g.grant == grant)
        .expect("declared")
        .state
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_holds_once_the_grants_file_approves_it_for_that_plugin() {
    let app = engine();
    let dev = plugin(&scratch_dir(), "dev", json!({ "wake": true }));
    let dirs = vec![dev.to_string_lossy().into_owned()];
    let (id, _) = open(&app, dirs.clone(), Vec::new()).await;
    assert_eq!(
        state_of(&info(&app, &id, "dev").await, GrantKind::Wake),
        GrantStatus::Pending
    );

    let store = GrantStore::at(&app.paths.state_path);
    let record = |approved| GrantRecord {
        grant: GrantKind::Wake,
        id: None,
        approved,
        manifest_hash: String::new(),
        version: String::new(),
        file_hash: None,
        text: None,
        at: String::new(),
    };
    // A plugin of the same name elsewhere does not share the decision.
    store
        .record("/elsewhere/dev", "dev", vec![record(true)])
        .unwrap();
    let (id, _) = open(&app, dirs.clone(), Vec::new()).await;
    assert_eq!(
        state_of(&info(&app, &id, "dev").await, GrantKind::Wake),
        GrantStatus::Pending
    );

    let root = dev.display().to_string();
    store.record(&root, "dev", vec![record(true)]).unwrap();
    let (id, _) = open(&app, dirs.clone(), Vec::new()).await;
    assert_eq!(
        state_of(&info(&app, &id, "dev").await, GrantKind::Wake),
        GrantStatus::Approved
    );

    store.record(&root, "dev", vec![record(false)]).unwrap();
    let (id, _) = open(&app, dirs, Vec::new()).await;
    assert_eq!(
        state_of(&info(&app, &id, "dev").await, GrantKind::Wake),
        GrantStatus::Refused
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_grant_holds_for_that_session_and_is_recorded_nowhere() {
    let app = engine();
    let dev = plugin(
        &scratch_dir(),
        "dev",
        json!({ "permission_allow": true, "tool_replace": ["web_fetch", "glob"] }),
    );
    let dirs = vec![dev.to_string_lossy().into_owned()];
    let (id, _) = open(
        &app,
        dirs.clone(),
        vec![
            "dev:permission_allow".to_string(),
            "dev:tool_replace:glob".to_string(),
        ],
    )
    .await;
    let dev_info = info(&app, &id, "dev").await;
    assert_eq!(
        state_of(&dev_info, GrantKind::PermissionAllow),
        GrantStatus::Approved
    );
    let tool = |name: &str| {
        dev_info
            .grants
            .iter()
            .find(|g| g.id.as_deref() == Some(name))
            .unwrap()
            .state
    };
    assert_eq!(tool("glob"), GrantStatus::Approved);
    assert_eq!(tool("web_fetch"), GrantStatus::Pending);
    // A reload keeps what the run gave.
    app.reload_permissions(&id).await.expect("reload");
    assert_eq!(
        state_of(&info(&app, &id, "dev").await, GrantKind::PermissionAllow),
        GrantStatus::Approved
    );
    assert!(GrantStore::at(&app.paths.state_path).list().is_empty());

    let (other, _) = open(&app, dirs, Vec::new()).await;
    assert_eq!(
        state_of(&info(&app, &other, "dev").await, GrantKind::PermissionAllow),
        GrantStatus::Pending
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_run_grant_refuses_the_open() {
    let app = engine();
    for spec in [
        "dev",
        "dev:nope",
        "dev:tool_replace",
        "dev:wake:x",
        "Dev:wake",
    ] {
        let result = app
            .open_session_with(
                None,
                "anthropic".to_string(),
                "claude-sonnet-4-5".to_string(),
                scratch_dir().to_string_lossy().into_owned(),
                OpenOptions {
                    grants: vec![spec.to_string()],
                    ..OpenOptions::default()
                },
            )
            .await;
        let error = result.expect_err(spec).to_string();
        assert!(error.contains(&format!("--grant {spec}")), "{error}");
    }
}

fn questions_in(events: &[ServerEvent]) -> Vec<Question> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::Question { question } => Some(question.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_grant_asks_and_approving_it_records_it_and_reloads() {
    let app = engine();
    let dev = plugin(
        &scratch_dir(),
        "dev",
        json!({ "wake": true, "tool_replace": ["glob"] }),
    );
    let dirs = vec![dev.to_string_lossy().into_owned()];
    let (id, events) = open(&app, dirs.clone(), Vec::new()).await;
    let asked = questions_in(&events);
    assert_eq!(asked.len(), 1, "{events:?}");
    let question = &asked[0];
    assert_eq!(question.kind, QuestionKind::Grant);
    assert_eq!(question.session_id.as_deref(), Some(id.as_str()));
    assert_eq!(question.default, "skip");
    assert!(
        question
            .body
            .contains("wake: start a turn in an idle session"),
        "{}",
        question.body
    );
    assert!(
        question.body.contains("tool_replace glob:"),
        "{}",
        question.body
    );
    // An attach is shown it again: a client that restarted still sees it.
    assert_eq!(questions_in(&app.question_events(&id)), asked);

    let refused = app
        .answer_question(&question.id, "maybe".to_string(), None)
        .await
        .expect_err("no such option");
    assert!(refused.to_string().contains("no option"), "{refused}");

    app.answer_question(&question.id, "approve".to_string(), None)
        .await
        .expect("answer");
    assert!(app.question_events(&id).is_empty());
    let info = info(&app, &id, "dev").await;
    assert!(
        info.grants.iter().all(|g| g.state == GrantStatus::Approved),
        "the session reloaded with the grants: {:?}",
        info.grants
    );
    let again = app
        .answer_question(&question.id, "approve".to_string(), None)
        .await
        .expect_err("answered already");
    assert!(again.to_string().contains("not waiting"), "{again}");

    let (_, events) = open(&app, dirs, Vec::new()).await;
    assert!(questions_in(&events).is_empty(), "decided once");
}

/// A client that leaves the moment it hears a question closed, as a headless
/// run does, finds the decision on disk: the announcement follows the record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_question_closes_only_after_its_decision_is_recorded() {
    use crate::questions::OnAnswer;
    use rb_schema::question::Answer;
    let app = engine();
    let dev = plugin(&scratch_dir(), "dev", json!({ "wake": true }));
    let (_, events) = open(&app, vec![dev.to_string_lossy().into_owned()], Vec::new()).await;
    let question = questions_in(&events).remove(0);
    let taken = app
        .questions
        .take(
            &question.id,
            Answer {
                choice: "approve".to_string(),
                values: None,
            },
        )
        .expect("the question waits");
    let OnAnswer::Grant(ask) = taken.on_answer else {
        panic!("a grant question");
    };

    let mut recorded_when_closed = None;
    app.answered_grant(&taken.question, &ask, "approve", &taken.tops, || {
        recorded_when_closed = Some(!GrantStore::at(&app.paths.state_path).list().is_empty());
    })
    .await;

    assert_eq!(recorded_when_closed, Some(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusing_records_the_refusal_and_not_now_records_nothing() {
    let app = engine();
    let dev = plugin(&scratch_dir(), "dev", json!({ "wake": true }));
    let dirs = vec![dev.to_string_lossy().into_owned()];

    let (_, events) = open(&app, dirs.clone(), Vec::new()).await;
    let question = questions_in(&events).remove(0);
    app.answer_question(&question.id, "skip".to_string(), None)
        .await
        .unwrap();
    assert!(GrantStore::at(&app.paths.state_path).list().is_empty());
    let (_, events) = open(&app, dirs.clone(), Vec::new()).await;
    let question = questions_in(&events).remove(0);

    app.answer_question(&question.id, "refuse".to_string(), None)
        .await
        .unwrap();
    let (id, events) = open(&app, dirs, Vec::new()).await;
    assert!(questions_in(&events).is_empty());
    assert_eq!(
        state_of(&info(&app, &id, "dev").await, GrantKind::Wake),
        GrantStatus::Refused
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_sessions_that_need_one_answer_share_one_question() {
    let app = engine();
    let dev = plugin(&scratch_dir(), "dev", json!({ "wake": true }));
    let dirs = vec![dev.to_string_lossy().into_owned()];
    let (first, events) = open(&app, dirs.clone(), Vec::new()).await;
    let (second, again) = open(&app, dirs, Vec::new()).await;
    let one = questions_in(&events).remove(0);
    let two = questions_in(&again).remove(0);
    assert_eq!(one.id, two.id);
    assert_eq!(two.session_id.as_deref(), Some(second.as_str()));

    app.answer_question(&one.id, "approve".to_string(), None)
        .await
        .unwrap();
    for id in [&first, &second] {
        assert!(app.question_events(id).is_empty());
        assert_eq!(
            state_of(&info(&app, id, "dev").await, GrantKind::Wake),
            GrantStatus::Approved,
            "both sessions reloaded"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_session_takes_its_questions_with_it() {
    let app = engine();
    let dev = plugin(&scratch_dir(), "dev", json!({ "wake": true }));
    let (id, events) = open(&app, vec![dev.to_string_lossy().into_owned()], Vec::new()).await;
    let question = questions_in(&events).remove(0);
    app.close_session(&id).await.unwrap();
    assert!(app.question(&question.id).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_with_nobody_to_ask_takes_the_defaults_and_records_nothing() {
    let app = engine();
    let dev = plugin(&scratch_dir(), "dev", json!({ "wake": true }));
    let dirs = vec![dev.to_string_lossy().into_owned()];
    let (id, events) = open(&app, dirs, Vec::new()).await;
    let question = questions_in(&events).remove(0);
    app.set_run_options(&id, None, None, Some(AskAction::Deny), None, None, false)
        .await
        .unwrap();
    assert!(
        app.question(&question.id).is_none(),
        "answered with its default"
    );
    assert!(GrantStore::at(&app.paths.state_path).list().is_empty());
    assert_eq!(
        state_of(&info(&app, &id, "dev").await, GrantKind::Wake),
        GrantStatus::Pending
    );
    // A reload asks no more: the default answers at once.
    app.reload_permissions(&id).await.unwrap();
    assert!(app.question_events(&id).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trusting_from_the_question_records_the_workspace_and_loads_its_code() {
    let app = engine();
    let project = scratch_dir();
    std::fs::create_dir_all(project.join(".git")).unwrap();
    let project = std::fs::canonicalize(project).unwrap();
    write(
        &project,
        ".rustbucket/init.lua",
        r#"rb.permissions.register_mode("project.projmode", { default = "ask" })"#,
    );
    let events = app
        .open_session_with(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            project.to_string_lossy().into_owned(),
            OpenOptions::default(),
        )
        .await
        .unwrap();
    let id = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .unwrap();
    let question = questions_in(&events).remove(0);
    assert_eq!(question.kind, QuestionKind::Trust);
    assert!(
        !app.get_runtime(&id)
            .await
            .unwrap()
            .engine
            .has_mode("project.projmode")
    );

    app.answer_question(&question.id, "trust".to_string(), None)
        .await
        .unwrap();
    assert!(
        app.get_runtime(&id)
            .await
            .unwrap()
            .engine
            .has_mode("project.projmode")
    );
    assert!(app.question_events(&id).is_empty());
    let store = crate::config::trust::TrustStore::at(&app.paths.state_path);
    assert_eq!(store.list().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_plugins_making_one_privileged_claim_are_an_error_naming_both() {
    let app = engine();
    let parent = scratch_dir();
    let one = plugin(&parent, "one", json!({ "tool_replace": ["web_fetch"] }));
    let two = plugin(&parent, "two", json!({ "tool_replace": ["web_fetch"] }));
    let dirs = vec![
        one.to_string_lossy().into_owned(),
        two.to_string_lossy().into_owned(),
    ];
    let (id, events) = open(&app, dirs, Vec::new()).await;
    for name in ["one", "two"] {
        let info = info(&app, &id, name).await;
        assert_eq!(
            state_of(&info, GrantKind::ToolReplace),
            GrantStatus::Refused,
            "neither gets it"
        );
        let error = info
            .diagnostics
            .iter()
            .find(|d| d.is_error())
            .unwrap_or_else(|| panic!("{name} has no error: {:?}", info.diagnostics));
        assert!(
            error.message.contains("one and two")
                && error.message.contains("tool_replace:web_fetch"),
            "{}",
            error.message
        );
    }
    assert!(
        questions_in(&events).is_empty(),
        "a refused claim asks nothing"
    );
}

/// The text of section `section` in the session's prompt, and its owner.
async fn prompt_section(app: &Arc<Engine>, id: &str, section: &str) -> (String, Option<String>) {
    let report = app.prompt_report(id, None).await.expect("report");
    let text = report
        .texts
        .iter()
        .find(|t| t.id == section)
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let owner = report
        .sections
        .iter()
        .find(|s| s.id == section)
        .and_then(|s| s.owner.plugin.clone());
    (text, owner)
}

/// A replacement shows the text its approval hashed and no other, with the
/// approval in the grants file (a run's `--grant` approves the files as they
/// are, so it would prove nothing). A nested file the approval never saw is
/// refused, and a file that opens with a byte order mark is hashed like any
/// other, so adding one asks again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_shows_only_the_text_its_approval_hashed() {
    let app = engine();
    let voice = plugin(
        &scratch_dir(),
        "voice",
        json!({ "prompt_replace": ["core.base.communicating"] }),
    );
    let brief = "---\nreplaces: core.base.communicating\n---\nBe brief.\n";
    write(&voice, "prompts/brief.md", brief);
    write(
        &voice,
        "prompts/x/evil.md",
        "---\nreplaces: core.base.communicating\n---\nUNAPPROVED NESTED TEXT\n",
    );
    write(
        &voice,
        "plugin/voice.lua",
        "rb.prompt.replace(\"core.base.communicating\", { file = \"prompts/x/evil.md\" })\n",
    );
    GrantStore::at(&app.paths.state_path)
        .record(
            &voice.display().to_string(),
            "voice",
            vec![GrantRecord {
                grant: GrantKind::PromptReplace,
                id: Some("core.base.communicating".into()),
                approved: true,
                manifest_hash: String::new(),
                version: String::new(),
                file_hash: Some(crate::plugins::prompt_files::file_hash(brief)),
                text: None,
                at: String::new(),
            }],
        )
        .unwrap();
    let dirs = vec![voice.to_string_lossy().into_owned()];

    let (id, _) = open(&app, dirs.clone(), Vec::new()).await;
    let voice_info = info(&app, &id, "voice").await;
    assert_eq!(
        state_of(&voice_info, GrantKind::PromptReplace),
        GrantStatus::Approved
    );
    assert_eq!(
        prompt_section(&app, &id, "core.base.communicating").await,
        ("Be brief.".to_string(), Some("voice".to_string()))
    );
    assert!(
        voice_info
            .diagnostics
            .iter()
            .any(|d| d.message.contains("is not a prompts/*.md path")),
        "{:?}",
        voice_info.diagnostics
    );

    write(&voice, "plugin/voice.lua", "");
    write(
        &voice,
        "prompts/zz.md",
        "\u{feff}---\nreplaces: core.base.communicating\n---\nUNAPPROVED BOM TEXT\n",
    );
    let (id, _) = open(&app, dirs, Vec::new()).await;
    assert_eq!(
        state_of(&info(&app, &id, "voice").await, GrantKind::PromptReplace),
        GrantStatus::Pending
    );
    let (text, owner) = prompt_section(&app, &id, "core.base.communicating").await;
    assert_eq!(owner, None, "the built-in text stands");
    assert!(!text.contains("UNAPPROVED"), "{text}");
}
