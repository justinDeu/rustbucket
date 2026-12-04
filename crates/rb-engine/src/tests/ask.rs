//! `rb.ask` through the engine: a plugin-kind question the session's clients
//! answer, with its default when nobody can.

use super::*;
use crate::testing::{FnProvider, fake_config_in, text};
use rb_schema::question::QuestionKind;

/// A `prompt.submit` hook that asks, then refuses the prompt with the answer
/// as its reason, so the test reads the answer from the refusal.
const ASKING_HOOK: &str = r#"
rb.on("prompt.submit", function(ctx)
  local timeout = nil
  if ctx.text == "quick" then timeout = 100 end
  local answer = rb.ask({
    title = "Deploy now?",
    body = "The release branch is green.",
    options = { { id = "yes", label = "Deploy" }, { id = "no", label = "Wait" } },
    default = "no",
    timeout_ms = timeout,
  })
  return { block = "answer:" .. answer }
end)
"#;

/// Fields drop in order: the engine and what it runs go before its data
/// dir, or a write it still makes races the removal and leaves the dir.
struct Fixture {
    app: Arc<Engine>,
    id: String,
    _tmp: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = fake_config_in(tmp.path(), &["anthropic"]);
        let path = tmp.path().join("init.lua");
        let mut source = std::fs::read_to_string(&path).expect("init.lua");
        source.push_str(ASKING_HOOK);
        std::fs::write(&path, source).expect("init.lua");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join(".git")).expect("project");
        let app = Arc::new(build_engine(config).expect("build_engine"));
        let (provider, _) = FnProvider::new(|_, _| text("ok"));
        app.set_provider_for_test(provider).await;
        let (provider, model) = app.default_selection().await;
        let id = app
            .open_session(None, provider, model, project.to_string_lossy().to_string())
            .await
            .expect("open_session")
            .into_iter()
            .find_map(|event| match event {
                ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
                _ => None,
            })
            .expect("SessionOpened");
        Self { _tmp: tmp, app, id }
    }

    /// Attach a client, as a TUI does. It stays while the receiver lives.
    async fn attach(&self) -> tokio::sync::mpsc::UnboundedReceiver<Arc<rb_ipc::ServerMessage>> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.app.attach_writer(&self.id, tx).await.expect("attach");
        rx
    }
}

/// Submit `message` as a client does and return why the hook refused it.
async fn refusal(app: Arc<Engine>, id: String, message: &str) -> String {
    let error = app
        .submit_input(
            &id,
            "tui",
            crate::turns::Submission {
                content: message.to_string(),
                mentions: Vec::new(),
                images: Vec::new(),
                delivery: rb_ipc::Delivery::default(),
                client_msg_id: String::new(),
            },
        )
        .await
        .expect_err("the hook refuses every prompt");
    error.to_string()
}

async fn waiting_question(app: &Engine, id: &str) -> rb_schema::question::Question {
    for _ in 0..200 {
        if let Some(ServerEvent::Question { question }) = app.question_events(id).pop() {
            return question;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no question came");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hook_waits_for_the_answer_a_client_gives() {
    let fx = Fixture::new().await;
    let _client = fx.attach().await;
    let asking = tokio::spawn(refusal(fx.app.clone(), fx.id.clone(), "hi"));
    let question = waiting_question(&fx.app, &fx.id).await;
    assert_eq!(question.kind, QuestionKind::Plugin);
    assert_eq!(question.title, "Deploy now?");
    assert_eq!(question.default, "no");
    assert_eq!(question.source, None, "the user's own file asked");
    assert!(!asking.is_finished(), "the hook waits");
    fx.app
        .answer_question(&question.id, "yes".to_string(), None)
        .await
        .expect("answer");
    let reason = asking.await.unwrap();
    assert!(reason.contains("answer:yes"), "{reason}");
    assert!(fx.app.question_events(&fx.id).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_client_attached_the_default_comes_at_once() {
    let fx = Fixture::new().await;
    let reason = refusal(fx.app.clone(), fx.id.clone(), "hi").await;
    assert!(reason.contains("answer:no"), "{reason}");
    assert!(fx.app.question_events(&fx.id).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_its_timeout_the_question_takes_its_default_and_leaves_the_screen() {
    let fx = Fixture::new().await;
    let mut client = fx.attach().await;
    let reason = refusal(fx.app.clone(), fx.id.clone(), "quick").await;
    assert!(reason.contains("answer:no"), "{reason}");
    assert!(fx.app.question_events(&fx.id).is_empty());
    let mut shown = None;
    let mut closed = None;
    while let Ok(message) = client.try_recv() {
        for event in message.to_server_events() {
            match event {
                ServerEvent::Question { question } => shown = Some(question.id),
                ServerEvent::QuestionClosed { id, choice, .. } => closed = Some((id, choice)),
                _ => {}
            }
        }
    }
    let shown = shown.expect("the client was shown the question");
    assert_eq!(closed, Some((shown, None)), "and told it went unanswered");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_with_nobody_to_ask_takes_the_default() {
    let fx = Fixture::new().await;
    let _client = fx.attach().await;
    fx.app
        .set_run_options(
            &fx.id,
            None,
            None,
            Some(rb_ipc::AskAction::Deny),
            None,
            None,
            false,
        )
        .await
        .unwrap();
    let reason = refusal(fx.app.clone(), fx.id.clone(), "hi").await;
    assert!(reason.contains("answer:no"), "{reason}");
}
