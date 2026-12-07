//! The model's `ask` tool through the engine: a question of kind `model`
//! the session's clients answer as one `answers` list, a child agent's
//! question goes to the top-level session's clients, and with nobody to ask
//! the call returns at once instead of blocking. The shapes the tool
//! refuses are pinned in [`crate::ask`]'s own tests.

use super::*;
use crate::testing::{FnProvider, TestSession, fake_config, test_session, text, tool_calls};
use rb_tools::ToolContext;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Route the session's questions to its bus, as `open_session` does, and
/// attach a client. The client stays while the receiver lives.
async fn with_client(
    s: &TestSession,
) -> tokio::sync::mpsc::UnboundedReceiver<Arc<rb_ipc::ServerMessage>> {
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    s.app.questions.route(&s.id, bus);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    s.app.attach_writer(&s.id, tx).await.expect("attach");
    rx
}

/// Run a user turn on its own task, as a client's message does, so the test
/// can answer the question while the turn waits in the tool.
fn start_turn(
    s: &TestSession,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<Vec<ServerEvent>> {
    let app = s.app.clone();
    let id = s.id.clone();
    tokio::spawn(async move {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let approval = app
            .send_message(
                &id,
                vec![ContentBlock::Text {
                    text: "go".to_string(),
                }],
                tx,
                cancel,
            )
            .await
            .expect("send_message");
        let mut events = crate::testing::drain(rx);
        events.extend(approval);
        events
    })
}

/// The question the session's clients wait on, once it comes up.
async fn waiting_question(app: &Engine, id: &str) -> rb_schema::question::Question {
    for _ in 0..200 {
        if let Some(ServerEvent::Question { question }) = app.question_events(id).pop() {
            return question;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no question came");
}

/// A submitted answer: the `answers` list the tool's items expect.
fn submitted(answers: Value) -> Option<serde_json::Map<String, Value>> {
    Some(json!({ "answers": answers }).as_object().unwrap().clone())
}

fn parse(output: &str) -> Value {
    serde_json::from_str(output).unwrap_or_else(|error| panic!("{output}: {error}"))
}

/// One of each type: select, multi, confirm and text.
fn four_types() -> Value {
    json!({
        "questions": [
            {
                "header": "Auth",
                "question": "Which login should the CLI use?",
                "type": "select",
                "options": [
                    { "label": "OAuth", "recommended": true },
                    { "label": "API key" }
                ]
            },
            {
                "header": "Extras",
                "question": "Which parts should the PR carry?",
                "type": "multi",
                "options": [
                    { "label": "Tests" },
                    { "label": "Docs" },
                    { "label": "Bench" }
                ]
            },
            { "header": "Ship", "question": "Release today?", "type": "confirm" },
            {
                "header": "Branch",
                "question": "What should the branch be called?",
                "type": "text",
                "placeholder": "branch name"
            }
        ]
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answered_select_multi_confirm_and_text_come_back_in_order() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "ask", four_types())]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let _client = with_client(&s).await;
    let turn = start_turn(&s, CancellationToken::new());

    let question = waiting_question(&s.app, &s.id).await;
    assert_eq!(question.kind, rb_schema::question::QuestionKind::Model);
    assert_eq!(question.source.as_deref(), Some("main"));
    assert_eq!(question.items.len(), 4, "every question travels with it");
    s.app
        .answer_question(
            &question.id,
            "submit".to_string(),
            submitted(json!([
                { "answer": "OAuth" },
                { "answer": ["Tests", "Docs"] },
                { "answer": true },
                { "answer": "nd-ask", "note": "keeps it short" }
            ])),
        )
        .await
        .expect("answer");

    let events = turn.await.unwrap();
    assert!(
        super::tool_exec::approval_request(&events).is_none(),
        "asking never asks"
    );
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    let back = parse(&output);
    let answers = back["answers"].as_array().expect("answers");
    assert_eq!(answers.len(), 4);
    assert_eq!(answers[0]["header"], "Auth");
    assert_eq!(answers[0]["question"], "Which login should the CLI use?");
    assert_eq!(answers[0]["answer"], "OAuth");
    assert_eq!(answers[1]["answer"], json!(["Tests", "Docs"]));
    assert_eq!(answers[2]["answer"], true);
    assert_eq!(answers[3]["answer"], "nd-ask");
    assert_eq!(answers[3]["note"], "keeps it short");
    assert!(s.app.question_events(&s.id).is_empty());
    let names = requests.lock().unwrap()[0]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<Vec<_>>();
    assert!(names.contains(&"ask".to_string()), "{names:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_other_answer_carries_its_text() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "c1",
            "ask",
            json!({
                "questions": [{
                    "header": "Style",
                    "question": "Which framework?",
                    "type": "select",
                    "options": [
                        { "label": "Axum", "recommended": true },
                        { "label": "Actix" }
                    ]
                }]
            }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let _client = with_client(&s).await;
    let turn = start_turn(&s, CancellationToken::new());

    let question = waiting_question(&s.app, &s.id).await;
    s.app
        .answer_question(
            &question.id,
            "submit".to_string(),
            submitted(json!([{ "answer": "Other", "other": "Rocket" }])),
        )
        .await
        .expect("answer");
    turn.await.unwrap();

    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    let back = parse(&output);
    assert_eq!(back["answers"][0]["answer"], "Other");
    assert_eq!(back["answers"][0]["other"], "Rocket");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declined_card_tells_the_model_to_proceed_with_assumptions() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "c1",
            "ask",
            json!({
                "questions": [{
                    "header": "Target",
                    "question": "Which Rust edition should we target?",
                    "type": "select",
                    "options": [{ "label": "2021" }, { "label": "2024" }]
                }]
            }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let _client = with_client(&s).await;
    let turn = start_turn(&s, CancellationToken::new());

    let question = waiting_question(&s.app, &s.id).await;
    assert_eq!(question.default, "decline", "dismissing the card declines");
    s.app
        .answer_question(&question.id, "decline".to_string(), None)
        .await
        .expect("decline");
    turn.await.unwrap();

    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    let back = parse(&output);
    assert_eq!(back["declined"], true);
    assert_eq!(
        back["message"],
        "The user declined to answer. Ask in plain text or proceed with stated assumptions."
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_nobody_to_ask_the_call_returns_unavailable_at_once() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "ask", four_types())]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    // No route at all, then a routed session with no client attached, then a
    // run that set `on_ask` to deny: all three are nobody, and none blocks.
    s.send("go", CancellationToken::new()).await;
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    let unavailable = |output: &str| {
        let back = parse(output);
        assert_eq!(back["unavailable"], true, "{output}");
        assert_eq!(
            back["message"],
            "No user is available to answer. Decide yourself and state the assumption in your \
             reply."
        );
    };
    unavailable(&output);
    assert!(s.app.question_events(&s.id).is_empty());

    let bus = s.app.get_bus(&s.id).await.expect("bus");
    s.app.questions.route(&s.id, bus);
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c2", "ask", four_types())]),
        _ => text("done"),
    });
    s.app.set_provider_for_test(provider).await;
    let events = s.send("again", CancellationToken::new()).await;
    assert!(super::tool_exec::approval_request(&events).is_none());
    let (output, is_error) = s.result_of("c2").await;
    assert!(!is_error, "{output}");
    unavailable(&output);

    let _client = with_client(&s).await;
    s.app
        .set_run_options(&s.id, None, None, Some(AskAction::Deny), None, None, false)
        .await
        .unwrap();
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c3", "ask", four_types())]),
        _ => text("done"),
    });
    s.app.set_provider_for_test(provider).await;
    s.send("once more", CancellationToken::new()).await;
    let (output, is_error) = s.result_of("c3").await;
    assert!(!is_error, "{output}");
    unavailable(&output);
    assert!(s.app.question_events(&s.id).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_agents_question_goes_to_the_top_sessions_clients() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let _client = with_client(&s).await;

    // A child session of this one, routed as a spawn routes it, with the
    // tool called under the child's id and agent.
    let child = format!("{}-child", s.id);
    let mut record =
        SessionRecord::new("anthropic", "claude-sonnet-4-5", &s.work.to_string_lossy());
    record.id = child.clone();
    record.parent_id = Some(s.id.clone());
    s.app.insert_session_for_test(record).await;
    s.app.questions.route_child(&child, &s.id);

    let mut ctx = ToolContext::new(&s.work);
    ctx.session_id = child.clone();
    ctx.tool_use_id = "c1".to_string();
    ctx.agent = Some("researcher".to_string());
    ctx.cancel = Some(CancellationToken::new());
    let tool = crate::ask::AskTool::new(s.app.clone());
    let asking = tokio::spawn(async move { tool.run(four_types(), &ctx).await });

    let question = waiting_question(&s.app, &s.id).await;
    assert_eq!(question.session_id.as_deref(), Some(s.id.as_str()));
    assert_eq!(question.source.as_deref(), Some("researcher"));
    assert!(
        s.app.question_events(&child).is_empty(),
        "the child has no clients of its own"
    );
    s.app
        .answer_question(
            &question.id,
            "submit".to_string(),
            submitted(json!([
                { "answer": "OAuth" },
                { "answer": ["Tests"] },
                { "answer": false },
                { "answer": "nd-ask" }
            ])),
        )
        .await
        .expect("answer");
    let output = asking.await.unwrap();
    assert!(!output.is_error, "{}", output.text);
    assert_eq!(parse(&output.text)["answers"][0]["answer"], "OAuth");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_answer_is_refused_and_the_question_waits() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "c1",
            "ask",
            json!({
                "questions": [{
                    "header": "Auth",
                    "question": "Which login should the CLI use?",
                    "type": "select",
                    "options": [
                        { "label": "OAuth", "recommended": true },
                        { "label": "API key" }
                    ]
                }]
            }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let _client = with_client(&s).await;
    let turn = start_turn(&s, CancellationToken::new());

    let question = waiting_question(&s.app, &s.id).await;
    // A label the question does not offer, and the wrong number of entries.
    for bad in [
        submitted(json!([{ "answer": "SAML" }])),
        submitted(json!([])),
        submitted(json!([{ "answer": "Other" }])),
    ] {
        let refused = s
            .app
            .answer_question(&question.id, "submit".to_string(), bad)
            .await;
        assert!(refused.is_err(), "the answer was taken: {refused:?}");
        assert_eq!(
            s.app.question_events(&s.id).len(),
            1,
            "the question still waits"
        );
        assert!(!turn.is_finished(), "the call still waits");
    }
    s.app
        .answer_question(
            &question.id,
            "submit".to_string(),
            submitted(json!([{ "answer": "API key" }])),
        )
        .await
        .expect("answer");
    turn.await.unwrap();
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    assert_eq!(parse(&output)["answers"][0]["answer"], "API key");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_turn_withdraws_the_question() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "ask", four_types())]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let _client = with_client(&s).await;
    let cancel = CancellationToken::new();
    let turn = start_turn(&s, cancel.clone());

    let question = waiting_question(&s.app, &s.id).await;
    cancel.cancel();
    turn.await.unwrap();

    let (output, is_error) = s.result_of("c1").await;
    assert!(is_error, "{output}");
    assert!(output.contains("cancelled"), "{output}");
    assert!(
        s.app.question_events(&s.id).is_empty(),
        "the card leaves every client's screen"
    );
    assert!(s.app.question(&question.id).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_runs_the_ask_without_an_approval_card() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "c1",
            "ask",
            json!({
                "questions": [{
                    "header": "Target",
                    "question": "Which Rust edition should we target?",
                    "type": "select",
                    "options": [{ "label": "2021" }, { "label": "2024" }]
                }]
            }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "plan", "").await;
    // `install` swaps the runtime, so the mode the session opened in comes
    // back the way a client puts it.
    s.app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .unwrap();
    let _client = with_client(&s).await;
    let turn = start_turn(&s, CancellationToken::new());

    let question = waiting_question(&s.app, &s.id).await;
    s.app
        .answer_question(
            &question.id,
            "submit".to_string(),
            submitted(json!([{ "answer": "2024" }])),
        )
        .await
        .expect("answer");
    let events = turn.await.unwrap();
    assert!(
        super::tool_exec::approval_request(&events).is_none(),
        "asking is the user's own say, not a side effect"
    );
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    assert_eq!(parse(&output)["answers"][0]["answer"], "2024");
}

/// The call's own shape, refused where the tool can say how to fix it: the
/// unit tests in `crate::ask` pin every rejection; this checks the model
/// reads the reason as its tool result and the turn goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_input_is_a_tool_error_the_model_can_fix() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "c1",
            "ask",
            json!({
                "questions": [{
                    "header": "Ship",
                    "question": "Release today?",
                    "type": "confirm",
                    "options": [{ "label": "yes" }, { "label": "no" }]
                }]
            }),
        )]),
        _ => text("carrying on without asking"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    s.send("go", CancellationToken::new()).await;

    let (output, is_error) = s.result_of("c1").await;
    assert!(is_error, "{output}");
    assert!(
        output.contains("a `confirm` question takes no `options`"),
        "{output}"
    );
    assert!(s.app.question_events(&s.id).is_empty());
}

/// The tool is on by default, so a default session offers it; the option
/// turns it off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tool_is_on_by_default_and_the_option_turns_it_off() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "ask", four_types())]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    s.send("go", CancellationToken::new()).await;

    let names = requests.lock().unwrap()[0]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<Vec<_>>();
    assert!(names.contains(&"ask".to_string()), "{names:?}");
    // The call runs the tool, and nobody is attached to answer it.
    let (output, is_error) = s.result_of("c1").await;
    assert!(!is_error, "{output}");
    assert_eq!(parse(&output)["unavailable"], true, "{output}");

    super::session_options::install(&s, "rb.opt.tools = { ask = { enabled = false } }").await;
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c2", "ask", four_types())]),
        _ => text("done"),
    });
    s.app.set_provider_for_test(provider).await;
    s.send("again", CancellationToken::new()).await;
    let names = requests.lock().unwrap()[0]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<Vec<_>>();
    assert!(!names.contains(&"ask".to_string()), "{names:?}");
    assert!(names.contains(&"read_file".to_string()), "{names:?}");
    assert_eq!(
        s.result_of("c2").await,
        ("unknown tool: ask".to_string(), true)
    );
}
