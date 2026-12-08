//! The options of a non-interactive client (`SetRunOptions`): calls that
//! would ask are denied inline, a turn stops at its cap, and the options
//! reach a child agent only as far as they should.

use super::*;
use crate::testing::{FnProvider, TestSession, fake_config, test_session, text, tool_calls};
use serde_json::json;

/// Run a user turn the way the daemon does and return the events it sent.
async fn turn(s: &TestSession, message: &str) -> Vec<ServerEvent> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let approval = s
        .app
        .clone()
        .send_message(
            &s.id,
            vec![ContentBlock::Text {
                text: message.to_string(),
            }],
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("send_message");
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events.extend(approval);
    events
}

async fn set_options(s: &TestSession, max_turns: Option<u32>, on_ask: Option<AskAction>) {
    s.app
        .set_run_options(&s.id, None, max_turns, on_ask, None, None, false)
        .await
        .expect("set_run_options");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_would_ask_is_denied_and_the_turn_goes_on() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "shell", json!({ "command": "touch ran" }))]),
        _ => text("understood"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    set_options(&s, None, Some(AskAction::Deny)).await;

    let events = turn(&s, "go").await;

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ServerEvent::BatchApprovalRequested { .. })),
        "nothing may wait for an answer: {events:?}"
    );
    let denied = events.iter().find_map(|e| match e {
        ServerEvent::ToolDenied { tool, reason, .. } => Some((tool.clone(), reason.clone())),
        _ => None,
    });
    let (tool, reason) = denied.expect("a ToolDenied event");
    assert_eq!(tool, "shell");
    assert!(reason.contains("no one is present"), "{reason}");
    let (output, is_error) = s.result_of("c1").await;
    assert!(is_error);
    assert!(output.contains("Do not retry the same call"), "{output}");
    assert!(!s.work.join("ran").exists(), "a denied call must not run");
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "the model saw the denial and answered"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_option_the_same_call_still_asks() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "shell", json!({ "command": "touch ran" }))]),
        _ => text("understood"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = turn(&s, "go").await;

    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::BatchApprovalRequested { .. }))
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ServerEvent::ToolDenied { .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mode_that_denies_reports_a_denial_too() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c1", "write_file", json!({ "path": "x", "content": "y" }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "plan", "").await;

    let events = turn(&s, "go").await;

    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::ToolDenied { tool, .. } if tool == "write_file"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_stops_after_its_capped_number_of_answers() {
    let (provider, requests) = FnProvider::new(|call, _| {
        tool_calls(&[(
            &format!("c{call}"),
            "read_file",
            json!({ "path": "note.txt" }),
        )])
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    std::fs::write(s.work.join("note.txt"), "x").unwrap();
    set_options(&s, Some(3), None).await;

    let events = turn(&s, "loop").await;

    assert_eq!(requests.lock().unwrap().len(), 3, "no fourth request");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::TurnLimitReached { max_turns: 3, .. }))
    );
    // The transcript is valid to continue: every call has its result.
    for call in ["c0", "c1", "c2"] {
        s.result_of(call).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cap_counts_from_the_users_last_message() {
    let (provider, requests) = FnProvider::new(|call, _| {
        tool_calls(&[(
            &format!("c{call}"),
            "read_file",
            json!({ "path": "note.txt" }),
        )])
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    std::fs::write(s.work.join("note.txt"), "x").unwrap();
    set_options(&s, Some(2), None).await;

    turn(&s, "first").await;
    let events = turn(&s, "second").await;

    assert_eq!(
        requests.lock().unwrap().len(),
        4,
        "each user message gets its own two answers"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::TurnLimitReached { .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_ends_within_the_cap_reports_no_limit() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    set_options(&s, Some(1), None).await;

    let events = turn(&s, "go").await;

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ServerEvent::TurnLimitReached { .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_options_are_validated() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;

    let zero = s
        .app
        .set_run_options(&s.id, None, Some(0), None, None, None, false)
        .await;
    assert!(zero.is_err(), "a cap of zero would stop every turn");

    let unknown = s
        .app
        .set_run_options("nope", None, None, Some(AskAction::Deny), None, None, false)
        .await;
    assert!(unknown.is_err());

    let events = s
        .app
        .set_run_options(
            &s.id,
            Some("be brief".into()),
            Some(4),
            Some(AskAction::Deny),
            None,
            None,
            false,
        )
        .await
        .expect("valid options");
    assert!(matches!(events[0], ServerEvent::RunOptionsSet { .. }));
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    assert_eq!(runtime.turn_limits().max_turns, Some(4));
    assert_eq!(runtime.ask_policy(), AskPolicy::Deny);

    // Once a request went out, the prompt is fixed.
    turn(&s, "go").await;
    let late = s
        .app
        .set_run_options(
            &s.id,
            Some("too late".into()),
            None,
            None,
            None,
            None,
            false,
        )
        .await;
    assert!(late.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_inherits_the_denial_of_asks_and_not_the_cap() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    set_options(&s, Some(2), Some(AskAction::Deny)).await;

    let parent = s.app.get_runtime(&s.id).await.unwrap();
    let child = parent.child("plan".to_string());

    assert!(
        child.ask_policy() == AskPolicy::Deny,
        "a child must not stall on an approval"
    );
    assert_eq!(child.turn_limits().max_turns, None);
    assert_eq!(child.current_mode().await, "plan");
}

fn busy_of(activity: SessionActivity) -> (bool, bool) {
    (activity.live, activity.busy)
}

/// A run must not reopen or close a session that has work going, and a
/// handoff can leave exactly such a session live with nobody holding it
/// until its client comes back. The status counts the work, which ending
/// the session stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_reports_the_work_closing_it_would_lose() {
    use crate::teams::RuntimeTeam;
    use rb_agent::agents::TeamPolicy;

    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    assert_eq!(busy_of(s.app.session_status(&s.id).await), (true, false));
    assert_eq!(
        busy_of(s.app.session_status("unknown").await),
        (false, false)
    );

    // A turn in flight.
    s.app
        .active_turns
        .lock()
        .await
        .insert(s.id.clone(), CancellationToken::new());
    assert_eq!(busy_of(s.app.session_status(&s.id).await), (true, true));
    s.app.active_turns.lock().await.remove(&s.id);
    assert_eq!(busy_of(s.app.session_status(&s.id).await), (true, false));

    // A team the session created.
    s.app
        .team_runtime
        .teams
        .write()
        .await
        .create(RuntimeTeam {
            id: "t".to_string(),
            name: "t".to_string(),
            session_id: s.id.clone(),
            lead: None,
            members: Default::default(),
            policy: TeamPolicy::default(),
        })
        .expect("create a team");
    assert_eq!(busy_of(s.app.session_status(&s.id).await), (true, true));
    let status = s.app.session_status(&s.id).await;
    assert!(!status.turn);
    assert_eq!(status.clients, 0);
    assert_eq!(
        status.work,
        rb_ipc::SessionWork {
            teams: 1,
            ..Default::default()
        }
    );
}
