//! Answers to a batch approval.

use super::*;

/// Put a session in the state the loop leaves behind when a turn pauses for
/// approval on one shell call: the assistant's `tool_use` in the transcript
/// and the matching pending approval. Returns the approval id.
async fn seed_pending_shell_approval(
    app: &Arc<Engine>,
    session_id: &str,
    tool_use_id: &str,
    command: &str,
) -> String {
    let args = serde_json::json!({ "command": command });
    let handle = app.get_session(session_id).await.expect("session");
    handle.lock().await.messages.push(TranscriptMessage::new(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: tool_use_id.to_string(),
            name: "shell".to_string(),
            input: args.clone(),
            preview: None,
        }],
    ));
    let approval_id = uuid::Uuid::new_v4().to_string();
    app.pending_approvals().lock().await.insert(
        approval_id.clone(),
        PendingApproval {
            session_id: session_id.to_string(),
            standing: true,
            tool_use_id: tool_use_id.to_string(),
            tool_name: "shell".to_string(),
            args,
            tool_asked: true,
            scope: Vec::new(),
            settled: Vec::new(),
            turn: None,
        },
    );
    approval_id
}

/// Regression: a shell tool approved out-of-band via
/// `handle_batch_approval` must run in the session's `working_dir`, not
/// the daemon's process cwd. Both the auto-allow path
/// (`run_turn_with_options`) and the post-approval path must call
/// `tool.run(args, cwd)`; passing the session's cwd is now the only
/// execution path — the old `tool.run(args)` fallback that used
/// `std::env::current_dir()` was removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approved_shell_runs_in_session_working_dir() {
    use rb_schema::transcript::ContentBlock;

    // A unique dir that is NOT the test process cwd, so a regressed
    // build (which would report the process cwd) cannot pass by luck.
    let work = TestDir::new();
    let work = std::fs::canonicalize(&work).expect("canonicalize");
    let work_str = work.to_string_lossy().to_string();

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", &work_str);
    let session_id = session.id.clone();
    app.insert_session_for_test(session).await;
    install_test_runtime(&app, &session_id).await;
    app.sessions
        .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
        .await;

    // Seed a pending approval for a `pwd` shell call, as if the engine
    // had asked the user mid-turn.
    let tool_use_id = uuid::Uuid::new_v4().to_string();
    let approval_id = seed_pending_shell_approval(&app, &session_id, &tool_use_id, "pwd").await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let decisions = std::collections::HashMap::from([(
        approval_id.clone(),
        rb_ipc::ApprovalDecision::approve_once(),
    )]);
    app.clone()
        .handle_batch_approval(
            &session_id,
            decisions,
            Vec::new(),
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("handle_batch_approval");

    // Find the tool_result for our approved call and confirm pwd ran
    // in the session working_dir.
    let mut pwd_output: Option<String> = None;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::MessageAdded { message } = &event {
            for block in &message.content {
                if let ContentBlock::ToolResult {
                    tool_use_id: tid,
                    output,
                    is_error,
                    ..
                } = block
                    && tid == &tool_use_id
                {
                    assert!(!is_error, "shell pwd errored: {output}");
                    pwd_output = Some(output.clone());
                }
            }
        }
    }

    let pwd_output = pwd_output.expect("no tool_result for approved shell call");
    assert!(
        pwd_output.contains(&work_str),
        "approved shell ran in wrong cwd; pwd output was: {pwd_output}"
    );
}

/// Regression: a DENIED approval batch ends the turn early, but must still
/// emit `TurnCancelled` so the client resets its streaming state. Without
/// it, the TUI's `is_agent_running()` stays true, the spinner is stuck, and
/// Esc keeps cancelling instead of entering transcript navigation mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denied_batch_emits_turn_cancelled() {
    let work = TestDir::new();
    let work_str = work.to_string_lossy().to_string();

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", &work_str);
    let session_id = session.id.clone();
    app.insert_session_for_test(session).await;
    install_test_runtime(&app, &session_id).await;
    app.sessions
        .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
        .await;

    let tool_use_id = uuid::Uuid::new_v4().to_string();
    let approval_id = seed_pending_shell_approval(&app, &session_id, &tool_use_id, "pwd").await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let decisions =
        std::collections::HashMap::from([(approval_id.clone(), rb_ipc::ApprovalDecision::deny())]);
    app.clone()
        .handle_batch_approval(
            &session_id,
            decisions,
            Vec::new(),
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("handle_batch_approval");

    let mut saw_turn_cancelled = false;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::TurnCancelled { session_id: sid } = &event {
            assert_eq!(sid, &session_id);
            saw_turn_cancelled = true;
        }
    }
    assert!(
        saw_turn_cancelled,
        "denied batch must emit TurnCancelled so the client clears streaming state"
    );
}

/// Regression: held auto-allow tools in a mixed parallel batch (some
/// tools need approval, some auto-allow) must be stashed when the turn
/// pauses on the batch, so the approval continuation can run them. They
/// were once announced in the event but never stored, so
/// `held_tools().remove(session)` came back empty and the held tools never
/// produced a tool_result.
#[tokio::test]
async fn held_tools_are_stashed_from_a_paused_turn() {
    use rb_ipc::HeldToolInfo;

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let session_id = "sess-held".to_string();
    let held = vec![HeldCall {
        policy_key: "regular".into(),
        repo_programs_off: false,
        reviewed: None,
        info: HeldToolInfo {
            tool_use_id: "call_read".to_string(),
            tool_name: "read_file".to_string(),
            args: serde_json::json!({ "path": "x.txt" }),
        },
        settled: Vec::new(),
    }];

    let event = app
        .record_turn_outcome(
            &session_id,
            TurnOutcome::AwaitingApproval {
                asks: Vec::new(),
                held,
            },
        )
        .await;
    assert!(
        matches!(
            &event,
            Some(ServerEvent::BatchApprovalRequested { held_allow, .. })
                if held_allow.len() == 1 && held_allow[0].tool_name == "read_file"
        ),
        "the held tool is announced: {event:?}"
    );

    // The continuation consumes via remove(); it must find the held tool.
    let stored = app.held_tools().lock().await.remove(&session_id);
    assert_eq!(
        stored.as_ref().map(|v| v.len()),
        Some(1),
        "held auto-allow tools must be stashed for the approval continuation"
    );
    assert_eq!(stored.unwrap()[0].info.tool_name, "read_file");
}

/// A user deny halts the turn and waits for fresh user input — it must
/// NOT feed the denial back to the model and continue. We use the echo
/// provider (which appends an assistant "ack" turn if the loop runs) as
/// a tripwire: after a deny, no such assistant message may appear.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_deny_halts_turn_without_continuing() {
    use rb_schema::transcript::{ContentBlock, Role};

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let session_id = session.id.clone();
    app.insert_session_for_test(session).await;
    let handle = app.get_session(&session_id).await.expect("session handle");
    install_test_runtime(&app, &session_id).await;
    app.sessions
        .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
        .await;

    let tool_use_id = uuid::Uuid::new_v4().to_string();
    let approval_id = seed_pending_shell_approval(&app, &session_id, &tool_use_id, "echo hi").await;

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let decisions =
        std::collections::HashMap::from([(approval_id.clone(), rb_ipc::ApprovalDecision::deny())]);
    app.clone()
        .handle_batch_approval(
            &session_id,
            decisions,
            Vec::new(),
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("handle_batch_approval");

    let sess = handle.lock().await;
    // The denial tool_result must be present, and say who denied it...
    let denial = sess
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id: tid,
                output,
                is_error,
                ..
            } if tid.as_str() == tool_use_id.as_str() => Some((output.clone(), *is_error)),
            _ => None,
        });
    let (output, is_error) = denial.expect("denied tool should still get a tool_result");
    assert!(is_error, "a denial is an error result");
    assert!(
        output.contains("denied by the user"),
        "the result must say the user denied the call; got: {output}"
    );
    // ...but the turn must NOT have continued: the only assistant message
    // is the one that made the call.
    let assistant_messages = sess
        .messages
        .iter()
        .filter(|m| matches!(m.role, Role::Assistant))
        .count();
    assert_eq!(
        assistant_messages, 1,
        "user deny must halt the turn; found a new assistant message (loop continued)"
    );
}

/// Regression: a denied batch fires `turn.complete` outside any turn scope,
/// so cancelling the turn did not reach a handler that waited there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_denied_batch_reaches_its_turn_complete_hook() {
    let (provider, _) = crate::testing::FnProvider::new(|_, _| crate::testing::text("ok"));
    let s = crate::testing::test_session(
        fake_config(),
        provider,
        "regular",
        r#"
        rb.on("turn.complete", function(ctx)
          if ctx.stop_reason ~= "denied" then return end
          local ok, err = pcall(rb.async.sleep, 50000)
          log("waited " .. tostring(err))
        end, { timeout_ms = 60000 })
        "#,
    )
    .await;
    let approval_id = seed_pending_shell_approval(&s.app, &s.id, "call-1", "pwd").await;
    let cancel = CancellationToken::new();
    let answer = tokio::spawn({
        let (app, id, cancel) = (s.app.clone(), s.id.clone(), cancel.clone());
        async move {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            app.handle_batch_approval(
                &id,
                std::collections::HashMap::from([(approval_id, rb_ipc::ApprovalDecision::deny())]),
                Vec::new(),
                tx,
                cancel,
            )
            .await
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !s
        .hook_lines()
        .iter()
        .any(|line| line == "turn.complete denied")
    {
        assert!(Instant::now() < deadline, "turn.complete never ran");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), answer)
        .await
        .expect("the cancel reached the hook")
        .expect("the answer task")
        .expect("handle_batch_approval");
    assert!(
        s.hook_lines()
            .iter()
            .any(|line| line == "waited rb.Cancelled"),
        "{:?}",
        s.hook_lines()
    );
}

/// A standing answer makes the grant the card offered: a session answer for
/// `git status` allows every later `git status …` call and still asks about
/// `git status; rm x`. A decision that names the exact line keeps the
/// strictest grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_answer_makes_the_pattern_the_card_offered() {
    async fn standing_command(
        decision: rb_ipc::ApprovalDecision,
    ) -> rb_tools::permissions::CommandMatcher {
        let work = TestDir::new();
        let work = std::fs::canonicalize(&work).expect("canonicalize");
        let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
        install_echo_provider(&app).await;
        let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", &work.to_string_lossy());
        let session_id = session.id.clone();
        app.insert_session_for_test(session).await;
        install_test_runtime(&app, &session_id).await;
        app.sessions
            .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
            .await;

        let tool_use_id = uuid::Uuid::new_v4().to_string();
        let approval_id =
            seed_pending_shell_approval(&app, &session_id, &tool_use_id, "git status").await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.clone()
            .handle_batch_approval(
                &session_id,
                HashMap::from([(approval_id, decision)]),
                Vec::new(),
                tx,
                CancellationToken::new(),
            )
            .await
            .expect("handle_batch_approval");

        let runtime = app.get_runtime(&session_id).await.expect("runtime");
        let rules = runtime.engine.list_standing_allows();
        rules
            .iter()
            .filter(|(source, _)| *source == AllowSource::Session)
            .map(|(_, rule)| rule.matcher.command.clone())
            .next()
            .flatten()
            .expect("the session's standing allow")
    }

    // An answer that names no breadth takes the pattern the card offered.
    let pattern = standing_command(ApprovalDecision {
        scope: ApprovalScope::Session,
        ..ApprovalDecision::approve_once()
    })
    .await;
    assert_eq!(pattern.raw, None);
    assert_eq!(pattern.program.as_deref(), Some("git"));
    assert_eq!(pattern.args, ["status"]);
    assert!(pattern.plain && pattern.allow_extra_args && pattern.no_pipe);

    // A client that names the exact line keeps the strictest grant.
    let exact = standing_command(ApprovalDecision {
        scope: ApprovalScope::Session,
        grant: Some(rb_ipc::GrantBreadth::Exact),
        ..ApprovalDecision::approve_once()
    })
    .await;
    assert_eq!(exact.raw.as_deref(), Some("git status"));
}
