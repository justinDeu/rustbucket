//! Plan mode: the one file it writes, `exit_plan` and the four answers to
//! its card, and the inputs a user edits at an approval.

use super::tool_exec::approval_request;
use super::*;
use crate::testing::{
    FnProvider, HookScript, RecordingHooks, TestSession, fake_config, test_session,
    test_session_with_hooks, text, tool_calls,
};
use rb_ipc::{ApprovalChoice, ApprovalDecision, BatchApprovalItem};
use serde_json::json;

const PLAN: &str = "1. Add the flag to cli.rs.\n2. Test it.";

/// A provider whose first answer is `exit_plan` with `PLAN`, and whose later
/// answers end the turn.
fn exit_plan_provider() -> (
    Arc<FnProvider>,
    Arc<std::sync::Mutex<Vec<rb_providers::ProviderRequest>>>,
) {
    FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("call-plan", "exit_plan", json!({ "plan": PLAN }))]),
        _ => text("on it"),
    })
}

fn plan_item(events: &[ServerEvent]) -> &BatchApprovalItem {
    let (items, _) = approval_request(events).expect("exit_plan asks");
    assert_eq!(items.len(), 1);
    &items[0]
}

fn answer_with(
    item: &BatchApprovalItem,
    decision: ApprovalDecision,
) -> HashMap<String, ApprovalDecision> {
    HashMap::from([(item.approval_id.clone(), decision)])
}

async fn mode_of(s: &TestSession) -> String {
    s.app
        .get_runtime(&s.id)
        .await
        .expect("runtime")
        .current_mode()
        .await
}

// ---------------------------------------------------------------------------
// The plan file
// ---------------------------------------------------------------------------

/// Plan mode writes the session's plan file and nothing else. A write to any
/// other path is denied with a reason that says what to do instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_writes_the_plan_file_and_denies_every_other_write() {
    let (provider, requests) = {
        let plan_path = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen = plan_path.clone();
        let (provider, requests) = FnProvider::new(move |call, _| match call {
            0 => tool_calls(&[(
                "call-plan-file",
                "write_file",
                json!({ "path": seen.lock().unwrap().clone(), "content": "draft" }),
            )]),
            1 => tool_calls(&[(
                "call-other",
                "write_file",
                json!({ "path": "other.txt", "content": "x" }),
            )]),
            _ => text("ok"),
        });
        // The path is only known once the session exists.
        (provider, (requests, plan_path))
    };
    let (requests, plan_path) = requests;
    let s = test_session(fake_config(), provider, "plan", "").await;
    let plan_file = s.app.plan_path(&s.id);
    *plan_path.lock().unwrap() = plan_file.to_string_lossy().into_owned();
    assert!(
        !plan_file.parent().unwrap().exists(),
        "opening a session makes no plan directory"
    );

    let events = s.send("plan it", CancellationToken::new()).await;

    assert!(
        approval_request(&events).is_none(),
        "plan mode never asks about a write: {events:?}"
    );
    assert_eq!(std::fs::read_to_string(&plan_file).unwrap(), "draft");
    let (_, is_error) = s.result_of("call-plan-file").await;
    assert!(!is_error, "the plan file is writable");
    let (output, is_error) = s.result_of("call-other").await;
    assert!(is_error);
    assert!(
        output.contains("exit_plan") && output.contains("plan file"),
        "the reason says how to go on: {output}"
    );
    assert!(
        !s.work.join("other.txt").exists(),
        "nothing else was written"
    );
    assert_eq!(requests.lock().unwrap().len(), 3);
}

/// A session that never plans leaves nothing behind in the plans directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_never_plans_makes_no_plan_directory() {
    let (provider, _) = FnProvider::new(|_, _| text("hello"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    s.send("hi", CancellationToken::new()).await;
    assert!(!s.app.plan_path(&s.id).parent().unwrap().exists());
}

/// An allow the user gave for the session in another mode does not open what
/// plan mode closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_allow_given_in_another_mode_does_not_open_plan_mode() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-other",
            "write_file",
            json!({ "path": "other.txt", "content": "x" }),
        )]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "plan", "").await;
    // The user once allowed writes for the session, in another mode.
    let runtime = s.app.get_runtime(&s.id).await.expect("runtime");
    runtime
        .engine
        .add_session_rule(PermissionEngine::synthesize_allow_rule(
            &ToolName::from_str("write_file"),
            &json!({ "path": "other.txt" }),
            &s.work,
            AllowSource::Session,
            rb_schema::approval::GrantBreadth::Exact,
        ));

    s.send("plan it", CancellationToken::new()).await;

    let (_, is_error) = s.result_of("call-other").await;
    assert!(is_error, "plan mode still denies the write");
    assert!(!s.work.join("other.txt").exists());
}

/// `mode.changed` fires on every switch, a rewind that goes back to the mode
/// of the turns that stay included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_that_restores_a_mode_fires_mode_changed() {
    let hooks = RecordingHooks::new();
    let (provider, _) = FnProvider::new(|n, _| text(&format!("reply {n}")));
    let s =
        test_session_with_hooks(fake_config(), provider, "regular", "", Some(hooks.clone())).await;
    s.send("turn 1", CancellationToken::new()).await;
    // The user switches to plan mode for turn 2, through the daemon.
    s.app
        .set_permission_mode(&s.id, "plan".to_string())
        .await
        .expect("switch");
    s.send("turn 2", CancellationToken::new()).await;
    assert_eq!(hooks.of("mode.changed").len(), 1);

    let (revision, turns) = match s.app.list_turns(&s.id).await.unwrap().remove(0) {
        ServerEvent::TurnList {
            revision, turns, ..
        } => (revision, turns),
        other => panic!("expected TurnList, got {other:?}"),
    };
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &turns[1].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .expect("rewind");

    let changes = hooks.of("mode.changed");
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert_eq!(changes[1]["from"], "plan");
    assert_eq!(changes[1]["to"], "regular");
    assert_eq!(mode_of(&s).await, "regular");
}

/// Reload refuses to silently replace an unregistered mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_that_loses_the_mode_falls_back_to_the_default_mode() {
    let hooks = RecordingHooks::new();
    let (provider, _) = FnProvider::new(|_, _| text("hi"));
    let s =
        test_session_with_hooks(fake_config(), provider, "regular", "", Some(hooks.clone())).await;
    // A mode the config on disk does not define.
    s.app
        .get_runtime(&s.id)
        .await
        .expect("runtime")
        .set_mode("gone".to_string())
        .await;

    let events = s
        .app
        .reload_permissions(&s.id)
        .await
        .expect("a missing mode never refuses a reload");
    assert!(
        events.iter().any(|event| matches!(event,
            ServerEvent::MessageAdded { message }
                if format!("{:?}", message.content).contains("'gone'"))),
        "the diagnostic names the mode"
    );
    assert_eq!(mode_of(&s).await, "regular");
    let changes = hooks.of("mode.changed");
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0]["from"], "gone");
    assert_eq!(changes[0]["to"], "regular");
}

// ---------------------------------------------------------------------------
// exit_plan and its card
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_interactive_plan_requires_a_nonempty_submission() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => text("I looked at the project."),
        1 => tool_calls(&[("blank", "exit_plan", json!({"plan":"  "}))]),
        _ => tool_calls(&[("complete", "exit_plan", json!({"plan":PLAN}))]),
    });
    let s = test_session(fake_config(), provider, "plan", "").await;
    s.app
        .sessions
        .note_origin(&s.id, rb_schema::session::SessionOrigin::Tui);
    let events = s.send("plan it", CancellationToken::new()).await;
    assert_eq!(plan_item(&events).args["plan"], PLAN);
    assert!(s.result_of("blank").await.1);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(format!("{:?}", requests[0].messages).contains("submit a complete plan"));
    assert!(format!("{:?}", requests[1].messages).contains("Submit the complete plan now"));
}

#[tokio::test]
async fn an_interactive_plan_that_ignores_the_reminder_stops() {
    let (provider, requests) = FnProvider::new(|_, _| text("I looked at the project."));
    let s = test_session(fake_config(), provider, "plan", "").await;
    s.app
        .sessions
        .note_origin(&s.id, rb_schema::session::SessionOrigin::Tui);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let error = s
        .app
        .clone()
        .send_message(
            &s.id,
            vec![ContentBlock::Text {
                text: "plan it".into(),
            }],
            tx,
            CancellationToken::new(),
        )
        .await
        .expect_err("the model never submitted a plan");
    assert!(
        error.to_string().contains("did not call exit_plan"),
        "{error}"
    );
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert!(!s.app.plan_path(&s.id).exists());
}

/// The card of `exit_plan` lists the four answers and the editable plan, and
/// the plan is already on disk while it waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_plan_asks_with_four_choices_and_saves_the_plan_first() {
    let (provider, _) = exit_plan_provider();
    let s = test_session(fake_config(), provider, "plan", "").await;

    let events = s.send("plan it", CancellationToken::new()).await;

    let item = plan_item(&events);
    assert_eq!(item.tool_name, "exit_plan");
    assert_eq!(item.editable.as_deref(), Some("plan"));
    let choices: Vec<ApprovalChoice> = item.choices.iter().map(|c| c.choice).collect();
    assert_eq!(
        choices,
        [
            ApprovalChoice::PlanRegular,
            ApprovalChoice::PlanAuto,
            ApprovalChoice::PlanFresh,
            ApprovalChoice::PlanKeep
        ]
    );
    assert_eq!(
        std::fs::read_to_string(s.app.plan_path(&s.id)).unwrap(),
        PLAN,
        "the plan is saved before the user answers"
    );
    assert_eq!(mode_of(&s).await, "plan", "nothing changed yet");
}

/// Approve and switch to `regular` or `auto`: the mode changes, `mode.changed`
/// fires once with the old and the new mode, the call reports it, and the
/// turn goes on in the new mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approving_a_plan_switches_the_mode_and_the_turn_goes_on() {
    for (choice, mode) in [
        (ApprovalChoice::PlanRegular, "regular"),
        (ApprovalChoice::PlanAuto, "auto"),
    ] {
        let hooks = RecordingHooks::new();
        let (provider, requests) = exit_plan_provider();
        let s =
            test_session_with_hooks(fake_config(), provider, "plan", "", Some(hooks.clone())).await;
        let events = s.send("plan it", CancellationToken::new()).await;
        let item = plan_item(&events).clone();

        let (result, events) = s
            .answer(answer_with(&item, ApprovalDecision::choose(choice)))
            .await;
        result.expect("answer");

        assert_eq!(mode_of(&s).await, mode);
        assert!(events.iter().any(
            |event| matches!(event, ServerEvent::PermissionModeChanged { mode: m, .. } if m == mode)
        ));
        let changes = hooks.of("mode.changed");
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0]["from"], "plan");
        assert_eq!(changes[0]["to"], mode);
        let (output, is_error) = s.result_of("call-plan").await;
        assert!(!is_error, "{output}");
        assert!(
            output.contains(&format!("permission mode is now {mode}")),
            "{output}"
        );
        assert_eq!(requests.lock().unwrap().len(), 2, "the model carried on");
        assert_eq!(
            std::fs::read_to_string(s.app.plan_path(&s.id)).unwrap(),
            PLAN
        );
    }
}

/// Approve and run in auto, with no reviewer named: the plan goes on in
/// `regular`, and the client is told why auto did not start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approving_a_plan_for_auto_without_a_reviewer_runs_it_in_regular() {
    let (provider, _requests) = exit_plan_provider();
    let s = test_session(fake_config(), provider, "plan", "").await;
    // The session takes the user's config, which names no reviewer.
    std::fs::write(
        s.app.paths.init_lua_path(),
        "rb.providers.register('anthropic')\nrb.opt.permissions = { default_mode = 'regular' }\n",
    )
    .unwrap();
    s.app.reload_permissions(&s.id).await.expect("reload");
    assert_eq!(mode_of(&s).await, "plan");
    let events = s.send("plan it", CancellationToken::new()).await;
    let item = plan_item(&events).clone();
    let (result, events) = s
        .answer(answer_with(
            &item,
            ApprovalDecision::choose(ApprovalChoice::PlanAuto),
        ))
        .await;
    result.expect("answer");
    assert_eq!(mode_of(&s).await, "regular");
    // The notice comes after the mode change, which would clear it.
    let notice = events.iter().rposition(|event| {
        matches!(event,
        ServerEvent::ModeUnavailable { mode, fallback: Some(fallback), missing, .. }
            if mode == "auto" && fallback == "regular" && missing == &["provider", "model"])
    });
    let changed = events
        .iter()
        .rposition(|event| matches!(event, ServerEvent::PermissionModeChanged { .. }));
    assert!(notice.is_some() && notice > changed, "{events:?}");
    let (output, is_error) = s.result_of("call-plan").await;
    assert!(!is_error, "{output}");
    assert!(
        output.contains("permission mode is now regular"),
        "{output}"
    );
    // The choice of auto stands: naming a reviewer brings it.
    assert_eq!(
        s.app
            .store
            .load(&s.id)
            .await
            .unwrap()
            .permission_mode
            .as_deref(),
        Some("auto")
    );
    std::fs::write(
        s.app.paths.init_lua_path(),
        format!(
            "rb.providers.register('anthropic')\n{}",
            crate::testing::REGULAR_WITH_REVIEWER
        ),
    )
    .unwrap();
    s.app.reload_permissions(&s.id).await.expect("reload");
    assert_eq!(mode_of(&s).await, "auto");
}

/// Approve with a fresh session: the session that planned ends, a new empty
/// one is saved beside it in the same directory, and the client is told to
/// open it with the plan as its first message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approving_a_plan_for_a_fresh_session_hands_the_work_over() {
    let hooks = RecordingHooks::new();
    let (provider, requests) = exit_plan_provider();
    let s = test_session_with_hooks(fake_config(), provider, "plan", "", Some(hooks.clone())).await;
    s.handle.lock().await.workspace_roots = vec![rb_schema::session::WorkspaceRoot {
        path: "/srv/shared".to_string(),
        access: rb_schema::session::RootAccess::Read,
    }];
    let events = s.send("plan it", CancellationToken::new()).await;
    let item = plan_item(&events).clone();

    let (result, events) = s
        .answer(answer_with(
            &item,
            ApprovalDecision::choose(ApprovalChoice::PlanFresh),
        ))
        .await;
    result.expect("answer");

    let handoff = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::PlanHandoff {
                source_session_id,
                session_id,
                prompt,
            } => Some((
                source_session_id.clone(),
                session_id.clone(),
                prompt.clone(),
            )),
            _ => None,
        })
        .expect("PlanHandoff");
    assert_eq!(handoff.0, s.id);
    assert!(handoff.2.contains(PLAN), "the plan is the first message");
    let fresh = s.app.store().load(&handoff.1).await.expect("saved session");
    assert!(
        fresh.messages.is_empty(),
        "the client sends the first message"
    );
    assert_eq!(fresh.working_dir, s.handle.lock().await.working_dir);
    assert_eq!(fresh.workspace_roots.len(), 1, "the roots carry over");
    assert_eq!(
        std::fs::read_to_string(s.app.plan_path(&handoff.1)).unwrap(),
        PLAN,
        "the new session has the plan file too"
    );

    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "this session asks no more"
    );
    let (output, is_error) = s.result_of("call-plan").await;
    assert!(!is_error && output.contains("fresh session"), "{output}");
    assert!(hooks.of("mode.changed").is_empty(), "plan mode stays here");
    assert_eq!(mode_of(&s).await, "plan");
    assert!(
        hooks
            .of("turn.complete")
            .iter()
            .any(|ctx| ctx["stop_reason"] == "handoff"),
        "{:?}",
        hooks.of("turn.complete")
    );
}

/// Keep planning: the feedback is the call's result, the session stays in
/// plan mode, and the model carries on to revise the plan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_planning_returns_the_feedback_and_stays_in_plan_mode() {
    let (provider, requests) = exit_plan_provider();
    let s = test_session(fake_config(), provider, "plan", "").await;
    let events = s.send("plan it", CancellationToken::new()).await;
    let item = plan_item(&events).clone();

    let decision = ApprovalDecision {
        reason: Some("split step 2 in two".to_string()),
        ..ApprovalDecision::choose(ApprovalChoice::PlanKeep)
    };
    let (result, _) = s.answer(answer_with(&item, decision)).await;
    result.expect("answer");

    assert_eq!(mode_of(&s).await, "plan");
    let (output, is_error) = s.result_of("call-plan").await;
    assert!(!is_error);
    assert!(output.contains("split step 2 in two"), "{output}");
    assert!(output.contains("call exit_plan again"), "{output}");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "the model carried on");
}

/// A plain approval, from a client that knows no choices, takes the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_approval_of_a_plan_means_regular() {
    let (provider, _) = exit_plan_provider();
    let s = test_session(fake_config(), provider, "plan", "").await;
    let events = s.send("plan it", CancellationToken::new()).await;
    let item = plan_item(&events).clone();

    let (result, _) = s
        .answer(answer_with(&item, ApprovalDecision::approve_once()))
        .await;
    result.expect("answer");

    assert_eq!(mode_of(&s).await, "regular");
}

/// A denial is the user taking over: the turn ends, the mode stays, and the
/// call is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denying_a_plan_ends_the_turn_in_plan_mode() {
    let (provider, requests) = exit_plan_provider();
    let s = test_session(fake_config(), provider, "plan", "").await;
    let events = s.send("plan it", CancellationToken::new()).await;
    let item = plan_item(&events).clone();

    let (result, _) = s
        .answer(answer_with(
            &item,
            ApprovalDecision::deny_with_reason("not now"),
        ))
        .await;
    result.expect("answer");

    assert_eq!(mode_of(&s).await, "plan");
    let (output, is_error) = s.result_of("call-plan").await;
    assert!(is_error && output.contains("not now"), "{output}");
    assert_eq!(requests.lock().unwrap().len(), 1);
}

/// The plan the user edited on the card is the plan that is saved, and the
/// model is told they changed it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edited_plan_is_the_plan_that_is_saved() {
    let (provider, _) = exit_plan_provider();
    let s = test_session(fake_config(), provider, "plan", "").await;
    let events = s.send("plan it", CancellationToken::new()).await;
    let item = plan_item(&events).clone();

    let decision = ApprovalDecision {
        input: Some(json!({ "plan": "1. Only step one." })),
        ..ApprovalDecision::choose(ApprovalChoice::PlanRegular)
    };
    let (result, _) = s.answer(answer_with(&item, decision)).await;
    result.expect("answer");

    assert_eq!(
        std::fs::read_to_string(s.app.plan_path(&s.id)).unwrap(),
        "1. Only step one."
    );
    let (output, _) = s.result_of("call-plan").await;
    assert!(output.contains("edited the `plan` argument"), "{output}");
}

/// Outside plan mode the call is never asked about and does nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_plan_outside_plan_mode_does_nothing() {
    for mode in ["regular", "dangerous"] {
        let (provider, requests) = exit_plan_provider();
        let s = test_session(fake_config(), provider, mode, "").await;

        let events = s.send("hello", CancellationToken::new()).await;

        assert!(approval_request(&events).is_none(), "{mode}: {events:?}");
        let (output, is_error) = s.result_of("call-plan").await;
        assert!(
            is_error && output.contains("did nothing"),
            "{mode}: {output}"
        );
        assert_eq!(mode_of(&s).await, mode);
        assert_eq!(requests.lock().unwrap().len(), 2);
    }
}

/// The tool list is the same in every mode, so the provider's cache holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_plan_is_offered_in_every_mode() {
    let mut lists = Vec::new();
    for mode in ["plan", "regular", "dangerous"] {
        let (provider, requests) = FnProvider::new(|_, _| text("hi"));
        let s = test_session(fake_config(), provider, mode, "").await;
        s.send("hello", CancellationToken::new()).await;
        let requests = requests.lock().unwrap();
        lists.push(
            requests[0]
                .tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<Vec<_>>(),
        );
    }
    assert!(lists[0].contains(&"exit_plan".to_string()));
    assert_eq!(lists[0], lists[1]);
    assert_eq!(lists[1], lists[2]);
}

/// Only the session the user talks to can ask them to approve a plan: a child
/// agent is not offered the tool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_agent_is_not_offered_exit_plan() {
    let (provider, requests) = FnProvider::new(|_, _| text("hi"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    crate::testing::register_test_agent_with_tools(
        &s.app,
        &s.id,
        "child-test",
        rb_agent::agents::ToolCapability::All,
    )
    .await;

    let result = s
        .app
        .clone()
        .spawn_child(rb_agent::agents::SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: s.id.clone(),
            agent: "child-test".into(),
            task: "look around".into(),
            cwd: s.work.clone(),
            title: None,
            mode_override: Some("regular".into()),
            provider_override: None,
            model_override: None,
            effort: None,
            surface: rb_agent::agents::SpawnSurface::Inline,
            workspace_roots: Vec::new(),
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        })
        .await
        .expect("spawn_child");
    assert!(!result.is_error);

    let offered: Vec<String> = requests.lock().unwrap()[0]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert!(offered.contains(&"read_file".to_string()), "{offered:?}");
    assert!(!offered.contains(&"exit_plan".to_string()), "{offered:?}");
}

// ---------------------------------------------------------------------------
// Edited inputs
// ---------------------------------------------------------------------------

fn shell_provider() -> (
    Arc<FnProvider>,
    Arc<std::sync::Mutex<Vec<rb_providers::ProviderRequest>>>,
) {
    FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("call-shell", "shell", json!({ "command": "echo original" }))]),
        _ => text("done"),
    })
}

/// The user edits the command at the card: the edited command runs, the model
/// is told, and the transcript records the edited input with the result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edited_command_is_the_command_that_runs() {
    let (provider, requests) = shell_provider();
    let s = test_session(fake_config(), provider, "regular", "").await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the shell call asks");
    assert_eq!(items[0].editable.as_deref(), Some("command"));
    let item = items[0].clone();

    let decision = ApprovalDecision {
        input: Some(json!({ "command": "echo edited" })),
        ..ApprovalDecision::approve_once()
    };
    let (result, _) = s.answer(answer_with(&item, decision)).await;
    result.expect("answer");

    let (output, is_error) = s.result_of("call-shell").await;
    assert!(!is_error, "{output}");
    assert!(output.contains("edited the `command` argument"), "{output}");
    assert!(output.contains("Their version:\necho edited"), "{output}");
    assert!(
        output.ends_with("edited\n") || output.contains("\nedited"),
        "{output}"
    );
    assert!(!output.contains("\noriginal"), "{output}");
    // The result carries the input that ran.
    let recorded = s
        .handle
        .lock()
        .await
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id, input, ..
            } if tool_use_id == "call-shell" => input.clone(),
            _ => None,
        })
        .expect("the result records its input");
    assert_eq!(recorded["command"], "echo edited");
    assert_eq!(requests.lock().unwrap().len(), 2);
}

/// The note to the model quotes only a short edit. The transcript keeps the
/// whole input that ran on the result, whatever its length.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_edit_is_recorded_whole_on_the_result() {
    let (provider, _) = shell_provider();
    let s = test_session(fake_config(), provider, "regular", "").await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the shell call asks");
    let item = items[0].clone();

    let command = format!("echo {}", "z".repeat(900));
    let decision = ApprovalDecision {
        input: Some(json!({ "command": command })),
        ..ApprovalDecision::approve_once()
    };
    let (result, _) = s.answer(answer_with(&item, decision)).await;
    result.expect("answer");

    let (output, _) = s.result_of("call-shell").await;
    assert!(!output.contains("Their version"), "too long to quote");
    let handle = s.handle.lock().await;
    let recorded = handle
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id, input, ..
            } if tool_use_id == "call-shell" => input.clone(),
            _ => None,
        })
        .expect("the result records its input");
    assert_eq!(recorded["command"], command.as_str());
    let asked = handle
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolUse { id, input, .. } if id == "call-shell" => Some(input.clone()),
            _ => None,
        })
        .expect("the call");
    assert_eq!(
        asked["command"], "echo original",
        "the call keeps the model's"
    );
}

/// A card offers an edit only when the input holds the argument: an
/// `edit_file` call in the `edits` form has no `new_string` to change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_multi_edit_call_offers_nothing_to_edit() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            (
                "call-multi",
                "edit_file",
                json!({
                    "path": "a.txt",
                    "edits": [{ "old_string": "one", "new_string": "two" }],
                }),
            ),
            (
                "call-single",
                "edit_file",
                json!({ "path": "a.txt", "old_string": "one", "new_string": "two" }),
            ),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the edits ask");
    let editable = |tool_use: &str| {
        items
            .iter()
            .find(|item| item.args.get("edits").is_some() == (tool_use == "call-multi"))
            .map(|item| item.editable.clone())
            .expect("the item")
    };
    assert_eq!(editable("call-multi"), None);
    assert_eq!(editable("call-single").as_deref(), Some("new_string"));
}

/// An edit that changes anything but the editable argument is refused and the
/// batch keeps waiting, so a client can answer again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_of_another_argument_is_refused_and_the_batch_waits() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-write",
            "write_file",
            json!({ "path": "a.txt", "content": "one" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the write asks");
    let item = items[0].clone();

    let sneaky = ApprovalDecision {
        input: Some(json!({ "path": "/etc/passwd", "content": "one" })),
        ..ApprovalDecision::approve_once()
    };
    let (result, _) = s.answer(answer_with(&item, sneaky)).await;
    let err = result.expect_err("the edit is refused");
    assert!(
        err.to_string().contains("only `content` may change"),
        "{err}"
    );
    assert_eq!(s.pending_approval_count().await, 1, "still waiting");
    assert!(!s.work.join("a.txt").exists());

    let honest = ApprovalDecision {
        input: Some(json!({ "path": "a.txt", "content": "two" })),
        ..ApprovalDecision::approve_once()
    };
    let (result, _) = s.answer(answer_with(&item, honest)).await;
    result.expect("the honest edit runs");
    assert_eq!(
        std::fs::read_to_string(s.work.join("a.txt")).unwrap(),
        "two"
    );
}

/// An edit on a denial changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_sent_with_a_denial_is_ignored() {
    let (provider, _) = shell_provider();
    let s = test_session_with_hooks(
        fake_config(),
        provider,
        "regular",
        "",
        Some(RecordingHooks::answering(HookScript::default())),
    )
    .await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("asks");
    let item = items[0].clone();
    let decision = ApprovalDecision {
        input: Some(json!({ "command": "touch ran" })),
        ..ApprovalDecision::deny()
    };

    let (result, _) = s.answer(answer_with(&item, decision)).await;

    result.expect("denial");
    assert!(!s.work.join("ran").exists());
    let (output, is_error) = s.result_of("call-shell").await;
    assert!(is_error && output.contains("denied"), "{output}");
}
