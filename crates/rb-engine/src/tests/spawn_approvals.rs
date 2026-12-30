use super::*;
use rb_ipc::{BatchApprovalItem, ServerMessage};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

async fn watch(s: &TestSession) -> UnboundedReceiver<Arc<ServerMessage>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    s.app.get_bus(&s.id).await.unwrap().attach(tx);
    rx
}

async fn next_approval(rx: &mut UnboundedReceiver<Arc<ServerMessage>>) -> BatchApprovalItem {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = rx.recv().await.expect("session still attached");
            for event in message.to_server_events() {
                if let ServerEvent::BatchApprovalRequested { mut items, .. } = event {
                    assert_eq!(items.len(), 1);
                    return items.remove(0);
                }
            }
        }
    })
    .await
    .expect("child asks the attached parent")
}

async fn begin(
    s: &TestSession,
    name: &str,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<Result<SpawnResult>> {
    let context = s.app.top_level_spawn_context(&s.id).await.unwrap();
    let request = SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: name.to_string(),
        task: "do the work".into(),
        cwd: s.work.clone(),
        title: None,
        mode_override: None,
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let app = s.app.clone();
    tokio::spawn(async move { app.spawn_foreground(&context, request, cancel).await })
}

async fn respond(s: &TestSession, item: &BatchApprovalItem, answer: ApprovalDecision) {
    let mut answers = HashMap::from([(item.approval_id.clone(), answer)]);
    assert_eq!(
        s.app
            .answer_served_approvals(&s.id, &mut answers)
            .await
            .unwrap(),
        1
    );
    assert!(answers.is_empty());
}

async fn finish(task: tokio::task::JoinHandle<Result<SpawnResult>>) -> SpawnResult {
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("child ends")
        .expect("child task joins")
        .expect("spawn succeeded")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inherited_auto_child_and_grandchild_review_authorized_shell() {
    for nested in [false, true] {
        let (provider, requests) = per_agent(move |who, n, request| {
            if request.tools.is_empty() {
                let quoted = format!("{:?}", request.messages);
                assert!(
                    quoted.contains("write the authorized marker"),
                    "nested={nested} who={who} quoted={quoted}"
                );
                return text(r#"{"decision":"allow","reason":"authorized marker"}"#);
            }
            match (who, n) {
                ("lead", 0) => tool_calls(&[(
                    "child",
                    "spawn",
                    json!({"agent": if nested { "middle" } else { "executor" },
                        "background": false, "task":"delegated task is not consent"}),
                )]),
                ("middle", 0) => tool_calls(&[(
                    "grandchild",
                    "spawn",
                    json!({"agent":"executor", "task":"delegated task is not consent"}),
                )]),
                ("lead", _) | ("middle", _) => text("finished"),
                (_, 0) => tool_calls(&[(
                    "shell",
                    "shell",
                    json!({"command":"printf done > authorized"}),
                )]),
                _ => text("finished"),
            }
        });
        let s = test_session(fake_config(), provider, "auto",
            "rb.opt.permissions = {modes={auto={reviewer={provider='anthropic',model='claude-sonnet-4-5'}}}}"
        ).await;
        define(&s, agent("executor", &["shell"], SpawnAllowList::None, 0)).await;
        define(&s, spawner("middle", &["spawn", "shell"], &["executor"])).await;
        let mut rx = watch(&s).await;
        let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
        let intent = "write the authorized marker";
        tokio::time::timeout(
            Duration::from_secs(10),
            s.app.clone().send_owner_message_in(
                &s.id,
                vec![ContentBlock::Text {
                    text: intent.into(),
                }],
                intent.into(),
                tx,
                CancellationToken::new(),
                Default::default(),
            ),
        )
        .await
        .expect("Auto must not wait for human approval")
        .unwrap();
        assert!(
            s.work.join("authorized").exists(),
            "nested={nested} requests={:?}",
            requests.lock().unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(s.work.join("authorized")).unwrap(),
            "done"
        );
        let requests = requests.lock().unwrap();
        let reviews: Vec<_> = requests.iter().filter(|r| r.tools.is_empty()).collect();
        assert_eq!(reviews.len(), 1, "the shell really invokes the reviewer");
        assert!(format!("{:?}", reviews[0].messages).contains("printf done"));
        // The review payload tells the truth about where the child's
        // instruction came from: the root owner's message is the intent, the
        // delegated task is listed as untrusted, never authority, and the
        // owner flag is false.
        let payload = reviews[0]
            .messages
            .iter()
            .find_map(|message| {
                message.content.iter().find_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.clone()),
                    _ => None,
                })
            })
            .unwrap_or_else(|| panic!("nested={nested}: payload is text"));
        let value: serde_json::Value = serde_json::from_str(&payload)
            .unwrap_or_else(|e| panic!("nested={nested}: payload is JSON: {e}: {payload}"));
        assert_eq!(
            value["user_intent"],
            serde_json::json!(["write the authorized marker"]),
            "nested={nested}: the root owner's message is the intent: {payload}"
        );
        assert_eq!(
            value["latest_instruction_from_owner"], false,
            "nested={nested}: a child's delegated task is not the owner's voice: {payload}"
        );
        assert_eq!(
            value["untrusted_message_kinds_after_owner"],
            serde_json::json!(["text"]),
            "nested={nested}: the delegated task is listed as untrusted, by kind: {payload}"
        );
        assert!(
            !payload.contains("delegated task is not consent"),
            "nested={nested}: the delegated task's words never reach the reviewer: {payload}"
        );
        while let Ok(message) = rx.try_recv() {
            assert!(
                !message
                    .to_server_events()
                    .iter()
                    .any(|e| matches!(e, ServerEvent::BatchApprovalRequested { .. }))
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bundled_executor_inherits_allow_without_emitting_approval_cards() {
    let (provider, requests) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[(
            "write",
            "write_file",
            json!({"path":"written", "content":"done"}),
        )]),
        1 => tool_calls(&[(
            "shell",
            "shell",
            json!({"command":"printf done > shell-written"}),
        )]),
        _ => text("finished"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut rx = watch(&s).await;
    let result = finish(begin(&s, "executor", CancellationToken::new()).await).await;
    assert!(!result.is_error, "{}", result.output);
    for path in ["written", "shell-written"] {
        assert_eq!(std::fs::read_to_string(s.work.join(path)).unwrap(), "done");
    }
    while let Ok(message) = rx.try_recv() {
        for event in message.to_server_events() {
            assert!(!matches!(event, ServerEvent::BatchApprovalRequested { .. }));
        }
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(!result_in(&requests[1], "write").unwrap().1);
    assert!(!result_in(&requests[2], "shell").unwrap().1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bundled_executor_inherits_regular_and_asks_before_writes_and_shell() {
    let (provider, _) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[(
            "write",
            "write_file",
            json!({"path":"written", "content":"done"}),
        )]),
        1 => tool_calls(&[(
            "shell",
            "shell",
            json!({"command":"printf done > shell-written"}),
        )]),
        _ => text("finished"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut rx = watch(&s).await;
    let child = begin(&s, "executor", CancellationToken::new()).await;
    for path in ["written", "shell-written"] {
        let item = next_approval(&mut rx).await;
        assert_eq!(item.mode, "regular");
        assert!(!s.work.join(path).exists());
        respond(&s, &item, ApprovalDecision::approve_once()).await;
    }
    assert!(!finish(child).await.is_error);
    for path in ["written", "shell-written"] {
        assert_eq!(std::fs::read_to_string(s.work.join(path)).unwrap(), "done");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explore_can_request_approval_for_project_inspection_commands() {
    let (provider, requests) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[("inspect", "shell", json!({"command":"sh inspect-project"}))]),
        _ => text("finished"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    std::fs::write(s.work.join("inspect-project"), "echo project-summary").unwrap();
    let mut rx = watch(&s).await;
    let child = begin(&s, "explore", CancellationToken::new()).await;
    let item = next_approval(&mut rx).await;
    assert_eq!(item.mode, "regular");
    assert_eq!(
        s.app.spawns.roster_of(&s.id)[0].activity.as_deref(),
        Some("awaiting approval")
    );
    respond(&s, &item, ApprovalDecision::approve_once()).await;
    assert!(!finish(child).await.is_error);
    assert!(s.app.spawns.roster_of(&s.id)[0].activity.is_none());
    let (output, failed) = result_in(&requests.lock().unwrap()[1], "inspect").unwrap();
    assert!(!failed && output.contains("project-summary"), "{output}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bundled_executor_cannot_write_under_parent_plan() {
    let (provider, requests) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[(
            "write",
            "write_file",
            json!({"path":"forbidden", "content":"no"}),
        )]),
        _ => text("finished"),
    });
    let s = test_session(fake_config(), provider, "plan", "").await;
    let _result = finish(begin(&s, "executor", CancellationToken::new()).await).await;
    assert!(!s.work.join("forbidden").exists());
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(result_in(&requests[1], "write").unwrap().1);
}

async fn define_writer(s: &TestSession, name: &str) {
    let mut definition = agent(name, &["write_file"], SpawnAllowList::None, 0);
    definition.permission.mode = Some("regular".into());
    define(s, definition).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_approval_bubbles_and_resumes_the_same_restricted_turn_repeatedly() {
    let (provider, requests) = per_agent(|_, n, _| match n {
        0 => tool_calls(&[(
            "write-one",
            "write_file",
            json!({"path":"one", "content":"first"}),
        )]),
        1 => tool_calls(&[(
            "write-two",
            "write_file",
            json!({"path":"two", "content":"second"}),
        )]),
        _ => text("finished"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define_writer(&s, "worker").await;
    let mut rx = watch(&s).await;
    let child = begin(&s, "worker", CancellationToken::new()).await;
    for path in ["one", "two"] {
        let item = next_approval(&mut rx).await;
        assert!(item.served);
        assert!(item.reason.contains("Agent worker"));
        assert_eq!(item.cwd.as_deref(), s.work.to_str());
        assert_eq!(item.mode, "regular");
        assert_eq!(item.args["path"], path);
        assert!(!s.work.join(path).exists(), "unapproved tool did not run");
        assert!(!child.is_finished(), "approval did not end the child");
        respond(&s, &item, ApprovalDecision::approve_once()).await;
    }
    let result = finish(child).await;
    assert!(!result.is_error, "{}", result.output);
    assert_eq!(result.output, "finished");
    assert_eq!(
        std::fs::read_to_string(s.work.join("one")).unwrap(),
        "first"
    );
    assert_eq!(
        std::fs::read_to_string(s.work.join("two")).unwrap(),
        "second"
    );
    assert!(s.app.served_approvals_event(&s.id).await.is_none());
    let requests = requests_of(&requests, "worker");
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|request| tools_in(request) == ["write_file"])
    );
    assert!(!result_in(&requests[1], "write-one").unwrap().1);
    assert!(!result_in(&requests[2], "write-two").unwrap().1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_session_grant_does_not_grant_the_parent_or_a_sibling() {
    let (provider, _) = per_agent(|_, n, _| match n {
        0 => tool_calls(&[(
            "first",
            "write_file",
            json!({"path":"first", "content":"one"}),
        )]),
        1 => tool_calls(&[(
            "second",
            "write_file",
            json!({"path":"second", "content":"two"}),
        )]),
        _ => text("finished"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define_writer(&s, "worker").await;
    define_writer(&s, "sibling").await;
    let mut rx = watch(&s).await;
    let child = begin(&s, "worker", CancellationToken::new()).await;
    let item = next_approval(&mut rx).await;
    respond(
        &s,
        &item,
        ApprovalDecision {
            scope: ApprovalScope::Session,
            ..ApprovalDecision::approve_once()
        },
    )
    .await;
    let result = finish(child).await;
    assert!(!result.is_error, "{}", result.output);
    assert!(
        s.work.join("second").exists(),
        "the same child keeps its session grant"
    );
    // The sibling asks independently, even in the same working directory.
    let sibling = begin(&s, "sibling", CancellationToken::new()).await;
    let item = next_approval(&mut rx).await;
    respond(&s, &item, ApprovalDecision::deny()).await;
    assert!(finish(sibling).await.is_error);
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    let request = rb_tools::permissions::request::build_permission_request(
        &s.id,
        "regular",
        s.app.tools().get("write_file").unwrap().descriptor(),
        &json!({"path":"third", "content":"three"}),
        &s.work,
        &rb_tools::scope::ScopeRoots::new(&s.work, &[], None),
    )
    .unwrap();
    assert_eq!(
        runtime.engine.evaluate(request, "regular").unwrap().effect,
        rb_tools::permissions::PermissionEffect::Ask
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_batch_is_atomic_and_every_item_requires_its_own_answer() {
    let (provider, _) = per_agent(|_, n, _| match n {
        0 => tool_calls(&[
            ("one", "write_file", json!({"path":"one", "content":"one"})),
            ("two", "write_file", json!({"path":"two", "content":"two"})),
        ]),
        _ => text("should not continue after denial"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define_writer(&s, "worker").await;
    let mut rx = watch(&s).await;
    let child = begin(&s, "worker", CancellationToken::new()).await;
    let first = next_approval(&mut rx).await;
    respond(
        &s,
        &first,
        ApprovalDecision {
            scope: ApprovalScope::Session,
            ..ApprovalDecision::approve_once()
        },
    )
    .await;
    let second = next_approval(&mut rx).await;
    assert!(!s.work.join("one").exists());
    assert!(!s.work.join("two").exists());
    respond(
        &s,
        &second,
        ApprovalDecision::deny_with_reason("stop this batch"),
    )
    .await;
    let result = finish(child).await;
    assert!(result.is_error);
    assert!(result.output.contains("stop this batch"));
    assert!(!s.work.join("one").exists());
    assert!(!s.work.join("two").exists());
    let record = s.app.store().load(&result.child_session_id).await.unwrap();
    assert!(rb_agent::session::transcript::open_tool_calls(&record.messages).is_empty());
    for id in ["one", "two"] {
        assert_eq!(crate::testing::results_in(&record.messages, id).len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_child_withdraws_its_prompt_and_closes_its_tool_result() {
    let (provider, _) = per_agent(|_, _, _| {
        tool_calls(&[(
            "write",
            "write_file",
            json!({"path":"never", "content":"no"}),
        )])
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define_writer(&s, "worker").await;
    let mut rx = watch(&s).await;
    let cancel = CancellationToken::new();
    let child = begin(&s, "worker", cancel.clone()).await;
    let item = next_approval(&mut rx).await;
    cancel.cancel();
    let result = finish(child).await;
    assert!(result.is_error);
    assert!(!s.work.join("never").exists());
    assert!(s.app.served_approvals_event(&s.id).await.is_none());
    let record = s.app.store().load(&result.child_session_id).await.unwrap();
    assert!(rb_agent::session::transcript::open_tool_calls(&record.messages).is_empty());
    assert_eq!(
        crate::testing::results_in(&record.messages, "write").len(),
        1
    );
    let events =
        std::iter::from_fn(|| rx.try_recv().ok()).flat_map(|message| message.to_server_events());
    assert!(events.into_iter().any(|event| matches!(event, ServerEvent::BatchApprovalResolved { approval_ids, .. } if approval_ids.contains(&item.approval_id))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_child_approval_edits_remain_pending_and_valid_edits_run() {
    let (provider, requests) = per_agent(|_, n, _| match n {
        0 => tool_calls(&[(
            "write",
            "write_file",
            json!({"path":"original", "content":"original"}),
        )]),
        _ => text("finished"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define_writer(&s, "worker").await;
    let mut rx = watch(&s).await;
    let child = begin(&s, "worker", CancellationToken::new()).await;
    let item = next_approval(&mut rx).await;
    let mut invalid = HashMap::from([(
        item.approval_id.clone(),
        ApprovalDecision {
            input: Some(json!({"path":"elsewhere", "content":"edited"})),
            ..ApprovalDecision::approve_once()
        },
    )]);
    assert!(
        s.app
            .answer_served_approvals(&s.id, &mut invalid)
            .await
            .is_err()
    );
    assert!(s.app.served_approvals_event(&s.id).await.is_some());
    assert!(!child.is_finished());
    respond(
        &s,
        &item,
        ApprovalDecision {
            input: Some(json!({"path":"original", "content":"edited"})),
            ..ApprovalDecision::approve_once()
        },
    )
    .await;
    assert!(!finish(child).await.is_error);
    assert_eq!(
        std::fs::read_to_string(s.work.join("original")).unwrap(),
        "edited"
    );
    assert!(!s.work.join("elsewhere").exists());
    let requests = requests_of(&requests, "worker");
    assert!(
        result_in(&requests[1], "write")
            .unwrap()
            .0
            .contains("user edited")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_child_answers_are_scoped_and_unanswered_cards_survive() {
    let (provider, _) = per_agent(|name, n, _| match n {
        0 => tool_calls(&[("write", "write_file", json!({"path":name, "content":name}))]),
        _ => text("finished"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define_writer(&s, "one").await;
    define_writer(&s, "two").await;
    let mut rx = watch(&s).await;
    let one = begin(&s, "one", CancellationToken::new()).await;
    let first = next_approval(&mut rx).await;
    let two = begin(&s, "two", CancellationToken::new()).await;
    let second = next_approval(&mut rx).await;
    let mut wrong_session =
        HashMap::from([(first.approval_id.clone(), ApprovalDecision::approve_once())]);
    assert_eq!(
        s.app
            .answer_served_approvals("other", &mut wrong_session)
            .await
            .unwrap(),
        0
    );
    assert_eq!(wrong_session.len(), 1);
    respond(&s, &first, ApprovalDecision::approve_once()).await;
    assert!(!finish(one).await.is_error);
    assert!(!two.is_finished());
    assert!(!s.work.join("two").exists());
    let Some(ServerEvent::BatchApprovalRequested { items, .. }) =
        s.app.served_approvals_event(&s.id).await
    else {
        panic!("the other child's approval is recoverable on attach");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].approval_id, second.approval_id);
    respond(&s, &second, ApprovalDecision::deny()).await;
    assert!(finish(two).await.is_error);
    assert!(s.app.served_approvals_event(&s.id).await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_child_approvals_reach_the_root_not_the_unattached_parent() {
    let (provider, _) = per_agent(|name, n, _| match (name, n) {
        ("outer", 0) => tool_calls(&[(
            "spawn-inner",
            "spawn",
            json!({"agent":"inner", "task":"write"}),
        )]),
        ("inner", 0) => tool_calls(&[(
            "write",
            "write_file",
            json!({"path":"nested", "content":"yes"}),
        )]),
        _ => text("finished"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define(&s, spawner("outer", &["write_file"], &["inner"])).await;
    define_writer(&s, "inner").await;
    let mut rx = watch(&s).await;
    let outer = begin(&s, "outer", CancellationToken::new()).await;
    let item = next_approval(&mut rx).await;
    assert!(item.reason.contains("Agent inner"));
    assert_eq!(item.cwd.as_deref(), s.work.to_str());
    respond(&s, &item, ApprovalDecision::approve_once()).await;
    assert!(!finish(outer).await.is_error);
    assert_eq!(
        std::fs::read_to_string(s.work.join("nested")).unwrap(),
        "yes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnecting_the_last_approver_finishes_the_child_without_running_the_call() {
    let (provider, _) = per_agent(|_, _, _| {
        tool_calls(&[(
            "write",
            "write_file",
            json!({"path":"never", "content":"no"}),
        )])
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    define_writer(&s, "worker").await;
    let mut rx = watch(&s).await;
    let child = begin(&s, "worker", CancellationToken::new()).await;
    next_approval(&mut rx).await;
    drop(rx);
    let result = finish(child).await;
    assert!(result.is_error);
    assert!(result.output.contains("no client"));
    assert!(!s.work.join("never").exists());
    assert!(s.app.served_approvals_event(&s.id).await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_and_grandchild_edit_cards_carry_complete_proposed_diff_before_execution() {
    for nested in [false, true] {
        let (provider, _) = per_agent(|name, n, _| match (name, n) {
            ("outer", 0) => tool_calls(&[(
                "spawn-inner",
                "spawn",
                json!({"agent":"inner", "task":"edit"}),
            )]),
            (_, 0) => tool_calls(&[(
                "edit",
                "edit_file",
                json!({"path":"file", "old_string":"before", "new_string":"after"}),
            )]),
            _ => text("finished"),
        });
        let s = test_session(fake_config(), provider, "dangerous", "").await;
        std::fs::write(s.work.join("file"), "before\n").unwrap();
        let mut definition = agent("inner", &["edit_file"], SpawnAllowList::None, 0);
        definition.permission.mode = Some("regular".into());
        define(&s, definition).await;
        define(&s, spawner("outer", &["edit_file"], &["inner"])).await;
        let mut rx = watch(&s).await;
        let child = begin(
            &s,
            if nested { "outer" } else { "inner" },
            CancellationToken::new(),
        )
        .await;
        let item = next_approval(&mut rx).await;
        assert!(item.served && item.has_preview);
        let preview = item.preview.as_ref().unwrap();
        assert_eq!(preview.tool_use_id, "edit");
        assert_eq!(preview.args, item.args);
        assert_eq!(preview.revision.as_ref().unwrap().len(), 64);
        assert!(preview.text.contains("-1\tbefore"), "{}", preview.text);
        assert!(preview.text.contains("+1\tafter"), "{}", preview.text);
        assert_eq!(
            std::fs::read_to_string(s.work.join("file")).unwrap(),
            "before\n"
        );
        assert!(!child.is_finished());
        let ServerEvent::BatchApprovalRequested { items, .. } =
            s.app.served_approvals_event(&s.id).await.unwrap()
        else {
            panic!("recoverable card")
        };
        assert_eq!(items[0].preview.as_ref().unwrap().text, preview.text);
        respond(&s, &item, ApprovalDecision::approve_once()).await;
        assert!(!finish(child).await.is_error);
        assert_eq!(
            std::fs::read_to_string(s.work.join("file")).unwrap(),
            "after\n"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_edit_preview_revision_edit_missing_and_cancel_are_safe() {
    for case in ["stale", "edited", "missing", "cancel"] {
        let (provider, requests) = per_agent(|_, n, _| match n {
            0 => tool_calls(&[(
                "edit",
                "edit_file",
                json!({"path":"file", "old_string":"before", "new_string":"after"}),
            )]),
            _ => text("finished"),
        });
        let s = test_session(fake_config(), provider, "dangerous", "").await;
        let original = if case == "missing" {
            "no match\n"
        } else {
            "before\n"
        };
        std::fs::write(s.work.join("file"), original).unwrap();
        let mut definition = agent("worker", &["edit_file"], SpawnAllowList::None, 0);
        definition.permission.mode = Some("regular".into());
        define(&s, definition).await;
        let mut rx = watch(&s).await;
        let cancel = CancellationToken::new();
        let child = begin(&s, "worker", cancel.clone()).await;
        let item = next_approval(&mut rx).await;
        if case == "missing" {
            assert!(!item.has_preview);
            assert!(item.preview.is_none());
            assert!(item.reason.contains("Proposed diff unavailable"));
        }
        match case {
            "cancel" => {
                cancel.cancel();
                assert!(finish(child).await.is_error);
            }
            "edited" => {
                let mut input = item.args.clone();
                input["new_string"] = json!("replacement");
                respond(
                    &s,
                    &item,
                    ApprovalDecision {
                        input: Some(input.clone()),
                        ..ApprovalDecision::approve_once()
                    },
                )
                .await;
                let regenerated = next_approval(&mut rx).await;
                assert_ne!(regenerated.approval_id, item.approval_id);
                assert_eq!(regenerated.args, input);
                assert!(
                    regenerated
                        .preview
                        .as_ref()
                        .unwrap()
                        .text
                        .contains("+1\treplacement")
                );
                assert_eq!(
                    std::fs::read_to_string(s.work.join("file")).unwrap(),
                    original
                );
                respond(&s, &regenerated, ApprovalDecision::approve_once()).await;
                assert!(!finish(child).await.is_error);
                assert_eq!(
                    std::fs::read_to_string(s.work.join("file")).unwrap(),
                    "replacement\n"
                );
                continue;
            }
            _ => {
                if case == "stale" {
                    std::fs::write(s.work.join("file"), "before\nexternal change\n").unwrap();
                }
                respond(&s, &item, ApprovalDecision::approve_once()).await;
                finish(child).await;
                let requests = requests_of(&requests, "worker");
                let (error, is_error) = result_in(&requests[1], "edit").unwrap();
                assert!(is_error, "{error}");
                if case == "stale" {
                    assert!(error.contains("changed since the proposed diff"), "{error}");
                }
            }
        }
        let expected = if case == "stale" {
            "before\nexternal change\n"
        } else {
            original
        };
        assert_eq!(
            std::fs::read_to_string(s.work.join("file")).unwrap(),
            expected
        );
        assert!(s.app.served_approvals_event(&s.id).await.is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_edit_preview_does_not_read_or_disclose_an_unapproved_path() {
    let outside = rb_testing::TestDir::new();
    let path = outside.join("private");
    std::fs::write(&path, "before\nsecret not in arguments\n").unwrap();
    let proposed_path = path.clone();
    let (provider, _) = per_agent(move |_, n, _| match n {
        0 => tool_calls(&[(
            "edit",
            "edit_file",
            json!({"path":proposed_path, "old_string":"before", "new_string":"after"}),
        )]),
        _ => text("finished"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut definition = agent("worker", &["edit_file"], SpawnAllowList::None, 0);
    definition.permission.mode = Some("regular".into());
    define(&s, definition).await;
    let mut rx = watch(&s).await;
    let child = begin(&s, "worker", CancellationToken::new()).await;
    let item = next_approval(&mut rx).await;
    assert!(item.preview.is_none());
    assert!(!item.has_preview);
    assert!(
        !serde_json::to_string(&item)
            .unwrap()
            .contains("secret not in arguments")
    );
    respond(&s, &item, ApprovalDecision::deny()).await;
    assert!(finish(child).await.is_error);
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "before\nsecret not in arguments\n"
    );
}
