//! The engine saves through `SessionLog`, and a session directory belongs to
//! one process at a time.

use super::*;
use crate::inject::InjectSender;
use rb_agent::session::SessionLog;
use rb_agent::session::store::SessionLocked;
use rb_providers::ReasoningEffort;
use rb_schema::hook::NoteSpec;
use rb_schema::transcript::{TranscriptMessage, now_unix};
use std::sync::Mutex as StdMutex;

/// A log that saves to the engine's store and counts the saves it sees.
struct CountingLog {
    inner: Arc<SessionStore>,
    saves: Arc<StdMutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl SessionLog for CountingLog {
    async fn save(&self, record: &SessionRecord) -> anyhow::Result<()> {
        self.saves.lock().unwrap().push(record.id.clone());
        self.inner.save(record).await
    }

    async fn save_rewind(&self, record: &SessionRecord) -> anyhow::Result<()> {
        self.saves.lock().unwrap().push(record.id.clone());
        self.inner.save_with_mode(record).await
    }
}

/// The engine, what it saved, and a working directory, with the guard of
/// the directory its data lives in.
fn counting_engine() -> (
    tempfile::TempDir,
    Arc<Engine>,
    Arc<StdMutex<Vec<String>>>,
    String,
) {
    let (dir, config) = held_config();
    let cwd = config.paths.data_dir.to_string_lossy().into_owned();
    let saves = Arc::new(StdMutex::new(Vec::new()));
    let seen = saves.clone();
    let app = Engine::builder(config.paths, config.settings)
        .bundled_plugins(crate::testing::bundled_plugins())
        .session_log(move |inner| Arc::new(CountingLog { inner, saves: seen }))
        .build()
        .expect("build");
    (dir, Arc::new(app), saves, cwd)
}

fn saves_of(saves: &Arc<StdMutex<Vec<String>>>, id: &str) -> usize {
    saves.lock().unwrap().iter().filter(|s| *s == id).count()
}

async fn open(app: &Arc<Engine>, resume: Option<String>, cwd: &str) -> anyhow::Result<String> {
    let events = app
        .open_session(
            resume,
            "anthropic".into(),
            "claude-sonnet-4-5".into(),
            cwd.into(),
        )
        .await?;
    Ok(events
        .into_iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
            _ => None,
        })
        .expect("SessionOpened"))
}

/// Opening, an effort change, an added directory, a model switch, an
/// injected message and a fork each save the session, and each save reaches
/// the log the host gave the engine.
#[tokio::test]
async fn every_save_of_the_engine_goes_through_the_session_log() {
    let (_dir, app, saves, cwd) = counting_engine();
    let id = open(&app, None, &cwd).await.expect("open");
    assert!(saves_of(&saves, &id) >= 1, "opening saves the session");

    let before = saves_of(&saves, &id);
    app.set_reasoning_effort(&id, ReasoningEffort::High)
        .await
        .expect("effort");
    assert!(saves_of(&saves, &id) > before, "a changed effort is saved");

    let before = saves_of(&saves, &id);
    let extra = tempfile::tempdir().unwrap();
    app.add_workspace_root(&id, extra.path().to_str().unwrap())
        .await
        .expect("add dir");
    assert!(
        saves_of(&saves, &id) > before,
        "an added directory is saved"
    );

    let before = saves_of(&saves, &id);
    app.set_model(&id, "claude-haiku-4-5-20251001".to_string())
        .await
        .expect("model");
    for _ in 0..100 {
        if saves_of(&saves, &id) > before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(saves_of(&saves, &id) > before, "a model switch is saved");

    let before = saves_of(&saves, &id);
    let owner = InjectSender {
        client: "tui".to_string(),
        owner: true,
    };
    app.inject(
        &id,
        &owner,
        NoteSpec::new("say", "remember the milk"),
        false,
        rb_schema::hook::Framing::User,
    )
    .await
    .expect("inject");
    assert!(
        saves_of(&saves, &id) > before,
        "an injected message is saved"
    );

    // A session with two turns in it can be forked before the second: the
    // copy is saved too.
    app.inject(
        &id,
        &owner,
        NoteSpec::new("say", "and the eggs"),
        false,
        rb_schema::hook::Framing::User,
    )
    .await
    .expect("inject again");
    let handle = app.get_session(&id).await.unwrap();
    let second_turn = handle.lock().await.messages[1].id.clone();
    let events = app
        .fork_session(&id, Some(&second_turn), None)
        .await
        .expect("fork");
    let fork = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionForked { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionForked");
    assert_eq!(saves_of(&saves, &fork), 1, "the fork went through the log");
}

/// With no wrapper the log is the store itself, so a host that wants nothing
/// special pays nothing.
#[tokio::test]
async fn without_a_wrapper_saves_land_in_the_store() {
    let (_dir, config) = held_config();
    let app = Arc::new(build_engine(config).expect("build_engine"));
    let cwd = app.paths.data_dir.to_string_lossy().into_owned();
    let id = open(&app, None, &cwd).await.expect("open");
    let saved = app.store().peek(&id).await.expect("saved by the open");
    assert_eq!(saved.id, id);
    assert!(app.session_log().save(&saved).await.is_ok());
}

/// A second daemon on the same data directory cannot resume a session the
/// first holds, and says so. It can once the first closes the session.
#[tokio::test]
async fn a_second_engine_cannot_resume_a_session_the_first_writes() {
    let (_dir, config) = held_config();
    let cwd = config.paths.data_dir.to_string_lossy().into_owned();
    let first = Arc::new(build_engine(config.clone()).expect("first"));
    let second = Arc::new(build_engine(config).expect("second"));
    let id = open(&first, None, &cwd).await.expect("open");

    let err = open(&second, Some(id.clone()), &cwd)
        .await
        .expect_err("the session is held");
    assert!(err.downcast_ref::<SessionLocked>().is_some(), "{err:#}");
    assert!(
        err.to_string().contains("open in another process"),
        "{err:#}"
    );
    // A listing and an export read it all the same.
    assert_eq!(
        second
            .list_sessions(&SessionFilter::default())
            .await
            .unwrap()
            .len(),
        0,
        "an empty session is not listed"
    );
    assert!(second.store().peek(&id).await.is_ok());

    first.close_session(&id).await.expect("close");
    open(&second, Some(id.clone()), &cwd)
        .await
        .expect("the second takes it once the first lets go");
    // And now the first is the one that is refused.
    let err = open(&first, Some(id), &cwd).await.expect_err("held again");
    assert!(err.to_string().contains("another process"), "{err:#}");
}

/// A session whose daemon was killed mid-turn has a valid log. It resumes,
/// every `tool_use` has a result, and the session continues.
#[tokio::test]
async fn a_session_killed_mid_turn_resumes_with_every_tool_call_answered() {
    let (_dir, config) = held_config();
    let cwd = config.paths.data_dir.to_string_lossy().into_owned();
    let first = Arc::new(build_engine(config.clone()).expect("first"));
    let id = open(&first, None, &cwd).await.expect("open");
    {
        // The turn got as far as asking for a tool, then the daemon died.
        let handle = first.get_session(&id).await.unwrap();
        let mut session = handle.lock().await;
        session
            .messages
            .push(TranscriptMessage::user_text("list it"));
        session.messages.push(TranscriptMessage::new(
            rb_schema::transcript::Role::Assistant,
            vec![rb_schema::transcript::ContentBlock::ToolUse {
                id: "call-1".to_string(),
                name: "shell".to_string(),
                input: serde_json::json!({"command": "ls"}),
                preview: None,
            }],
        ));
        session.updated_at = now_unix();
        first.session_log().save(&session).await.unwrap();
    }
    // A torn last line, as a kill in the middle of an append leaves it.
    let log = first.store().log_path(&id);
    let mut bytes = std::fs::read(&log).unwrap();
    bytes.extend_from_slice(b"{\"t\":\"msg\",\"at\":1,\"m\":{\"id\":\"torn");
    std::fs::write(&log, bytes).unwrap();
    // The process is gone: so are its locks. The session is not closed, so
    // nothing is flushed that a kill would not have flushed.
    restart_daemon(first).await;

    let second = Arc::new(build_engine(config).expect("restarted daemon"));
    open(&second, Some(id.clone()), &cwd).await.expect("resume");
    let resumed = second.get_session(&id).await.unwrap();
    let session = resumed.lock().await;
    assert!(
        rb_agent::session::transcript::open_tool_calls(&session.messages).is_empty(),
        "every tool_use has a result"
    );
    drop(session);

    // The resumed session writes on, and what it wrote reads back.
    let saved = second.store().peek(&id).await.unwrap();
    assert!(rb_agent::session::transcript::open_tool_calls(&saved.messages).is_empty());
    assert_eq!(
        saved.messages.len(),
        3,
        "the user turn, the call, its answer"
    );
    assert_eq!(
        saved.messages[2].role,
        rb_schema::transcript::Role::Tool,
        "the answer sits right behind the call"
    );
}
