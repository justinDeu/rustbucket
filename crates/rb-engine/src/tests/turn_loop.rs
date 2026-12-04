//! The turn loop driven through `Engine`: tool calls, cancels, approval
//! holds, spawn results.

use super::*;

// The turn-loop integration tests exercise `run_turn_with_options` — the untested core turn loop —
// directly, with a mocked provider + the real session store, tools, and
// permission engine. They establish a harness that pins down the current
// behavior of the four load-bearing paths so a later decomposition of the
// function can be checked against them:
//   1. happy path  — user input -> assistant text -> tool call -> result
//                     -> session saved
//   2. cancellation mid-turn (partial flush + cancel notice)
//   3. permission hold (Ask) -> approval continuation runs the tool
//   4. spawn dispatch -> result merged back into the transcript
//
// They intentionally drive the loop the same way the daemon does, so the
// assertions are about observable transcript/store/event behavior rather
// than internal structure.
//
// The invariant under the cancellation tests: after a cancel, the persisted session
// must contain a matching `tool_result` for every `tool_use` block in
// the most recent assistant message. Anything less and the Anthropic
// API will 400 on the next turn.

/// A tool call truncated at the output token limit (StopReason::MaxTokens
/// with unparseable argument JSON) must not wedge the turn. The loop
/// should pair the dangling tool_use with a recoverable error
/// tool_result and continue, so the model can retry with a smaller call.
/// Regression for the wedge where a 20KB edit hit the token cap, left a
/// dangling tool_use, and the turn ended with no tool_result and no
/// approval prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_tool_call_yields_recoverable_error_and_continues() {
    use rb_agent::turn::{RunTurnOptions, run_turn_with_options};
    use rb_ipc::ServerEvent;
    use rb_providers::{ProviderEvent, StopReason};
    use rb_schema::transcript::ContentBlock;
    use std::sync::atomic::{AtomicU32, Ordering};

    // First request: a read_file tool_use whose argument JSON is cut off
    // mid-string (what a max-tokens cutoff produces), then MessageStop
    // with StopReason::MaxTokens. Second request: a plain EndTurn. A
    // correct loop dispatches the truncated call as a tool error and
    // continues, so the provider is hit twice.
    #[derive(Clone)]
    struct TruncatedToolProvider {
        calls: Arc<AtomicU32>,
    }
    #[async_trait::async_trait]
    impl Provider for TruncatedToolProvider {
        async fn send(
            &self,
            _: rb_providers::ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let _ = tx.send(Ok(ProviderEvent::MessageStart));
            if call == 0 {
                let id = "call-trunc".to_string();
                let _ = tx.send(Ok(ProviderEvent::ToolUseStart {
                    id: id.clone(),
                    name: "read_file".to_string(),
                }));
                // Unterminated JSON string: a tool call cut off mid-argument.
                let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
                    id: id.clone(),
                    partial_json: "{\"path\":\"a.txt\",\"x\":\"unterminated".to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::ToolUseStop { id }));
                let _ = tx.send(Ok(ProviderEvent::MessageStop {
                    stop_reason: StopReason::MaxTokens,
                    usage: None,
                }));
            } else {
                let _ = tx.send(Ok(ProviderEvent::TextDelta { text: "ok".into() }));
                let _ = tx.send(Ok(ProviderEvent::MessageStop {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                }));
            }
            Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
        }
    }

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let calls = Arc::new(AtomicU32::new(0));
    {
        app.providers
            .set_default_provider(Arc::new(TruncatedToolProvider {
                calls: calls.clone(),
            }))
            .await;
    }
    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let parent_id = parent.id.clone();
    let session_handle = Arc::new(Mutex::new(parent));
    app.sessions
        .insert_record(parent_id.clone(), session_handle.clone())
        .await;
    install_test_runtime(&app, &parent_id).await;
    app.sessions
        .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
        .await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    run_turn_with_options(
        &TurnSetup {
            hooks: app.get_runtime(&parent_id).await.unwrap().host.clone(),
            ..test_turn_setup(
                app.providers.default_slot().await.provider,
                app.tools(),
                scratch_dir(),
                "claude-sonnet-4-5".into(),
                app.get_runtime(&parent_id).await.unwrap().engine.clone(),
                "regular".into(),
            )
        },
        &mut *session_handle.lock().await,
        app.store().as_ref(),
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await
    .expect("run_turn_with_options");

    // The loop must recover and continue past the truncated call.
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "loop should dispatch the truncated tool then continue"
    );

    // A recoverable truncation tool error must have been surfaced.
    let mut saw_truncation_error = false;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::ToolError { error, .. } = event
            && error.contains("output token limit")
        {
            saw_truncation_error = true;
        }
    }
    assert!(
        saw_truncation_error,
        "expected a truncation tool error event for the malformed call"
    );

    // Transcript must stay valid: the dangling tool_use is paired with an
    // is_error tool_result.
    let session = session_handle.lock().await;
    let has_error_result = session.messages.iter().any(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { is_error: true, .. }))
    });
    assert!(
        has_error_result,
        "truncated tool_use must be paired with an error tool_result"
    );
}

/// Provider that emits an assistant message with N spawn tool_use
/// blocks, then on the second call returns a plain EndTurn. The first
/// turn's tool_use shape is what makes the orphan-prevention test
/// interesting — once we cancel, the loop must synthesize a
/// tool_result for each emitted tool_use id.
struct MultiSpawnOnceProvider {
    calls: std::sync::Arc<std::sync::atomic::AtomicU32>,
    n: usize,
}

#[async_trait::async_trait]
impl Provider for MultiSpawnOnceProvider {
    async fn send(
        &self,
        _request: rb_providers::ProviderRequest,
    ) -> Result<rb_providers::ProviderEventStream> {
        use rb_providers::{ProviderEvent, StopReason};
        use std::sync::atomic::Ordering;
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(Ok(ProviderEvent::MessageStart));
        if call == 0 {
            for i in 0..self.n {
                let id = format!("call-{i}");
                let _ = tx.send(Ok(ProviderEvent::ToolUseStart {
                    id: id.clone(),
                    name: "spawn".to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
                    id: id.clone(),
                    partial_json: serde_json::json!({
                        "agent": "any",
                        "task": format!("task-{i}"),
                    })
                    .to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::ToolUseStop { id }));
            }
            let _ = tx.send(Ok(ProviderEvent::MessageStop {
                stop_reason: StopReason::ToolUse,
                usage: None,
            }));
        } else {
            let _ = tx.send(Ok(ProviderEvent::TextDelta {
                text: "done".to_string(),
            }));
            let _ = tx.send(Ok(ProviderEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                usage: None,
            }));
        }
        Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
    }
}

/// The core safety invariant: cancel between sequential tool calls
/// must leave every tool_use answered with a tool_result. If even
/// one is orphaned the next API turn rejects the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_between_tools_synthesizes_tool_results_for_unrun_tool_uses() {
    use std::sync::atomic::{AtomicU32, Ordering};

    const N: usize = 4;
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    {
        app.providers
            .set_default_provider(Arc::new(MultiSpawnOnceProvider {
                calls: Arc::new(AtomicU32::new(0)),
                n: N,
            }))
            .await;
    }

    let parent = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let parent_id = parent.id.clone();
    let session_handle = Arc::new(Mutex::new(parent));
    app.sessions
        .insert_record(parent_id.clone(), session_handle.clone())
        .await;
    install_test_runtime(&app, &parent_id).await;
    app.sessions
        .insert_bus(parent_id.clone(), Arc::new(SessionBus::new(&parent_id)))
        .await;

    // Spawn handler that delays just enough for the first spawn to
    // start before the cancel fires. The handler itself doesn't need
    // to be cooperative — `run_turn_with_options` checks the token
    // BEFORE each tool, so the second and subsequent tool_uses are
    // the orphans we synthesize for.
    let cancel_token = CancellationToken::new();
    let cancel_for_handler = cancel_token.clone();
    let started_at_least_one = Arc::new(AtomicU32::new(0));
    let started = started_at_least_one.clone();
    let tools = tools_with_fake_spawn(&app, move |_input| {
        let started = started.clone();
        let cancel = cancel_for_handler.clone();
        async move {
            started.fetch_add(1, Ordering::SeqCst);
            // The first spawn fires the cancel signal so the loop bails
            // before dispatching later calls.
            cancel.cancel();
            tokio::time::sleep(Duration::from_millis(10)).await;
            rb_tools::ToolOutput::ok("ok")
        }
    });

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    run_turn_with_options(
        &TurnSetup {
            cancel: cancel_token,
            hooks: app.get_runtime(&parent_id).await.unwrap().host.clone(),
            ..test_turn_setup(
                app.providers.default_slot().await.provider,
                tools,
                scratch_dir(),
                "claude-sonnet-4-5".into(),
                app.get_runtime(&parent_id).await.unwrap().engine.clone(),
                "regular".into(),
            )
        },
        &mut *session_handle.lock().await,
        app.store().as_ref(),
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await
    .expect("run_turn_with_options should return Ok even when cancelled");

    // Validate the invariant: every assistant tool_use has a
    // matching tool_result somewhere after it in the transcript.
    let sess = session_handle.lock().await;
    use rb_schema::transcript::{ContentBlock, Role};
    let mut tool_use_ids: Vec<String> = Vec::new();
    let mut tool_result_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for m in sess.messages.iter() {
        for b in m.content.iter() {
            match b {
                ContentBlock::ToolUse { id, .. } if matches!(m.role, Role::Assistant) => {
                    tool_use_ids.push(id.clone());
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    tool_result_ids.insert(tool_use_id.clone());
                }
                _ => {}
            }
        }
    }
    assert_eq!(tool_use_ids.len(), N, "provider emitted N tool_use blocks");
    for id in &tool_use_ids {
        assert!(
            tool_result_ids.contains(id),
            "tool_use {id} has no matching tool_result; transcript would 400 on next turn"
        );
    }
}

/// Cancel before the loop even starts a tool call. With no
/// pre-existing assistant tool_use blocks the synthesize pass is a
/// no-op, and the loop should simply return Ok(()).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_before_first_iteration_returns_cleanly() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;

    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let session_id = session.id.clone();
    let session_handle = Arc::new(Mutex::new(session));
    app.sessions
        .insert_record(session_id.clone(), session_handle.clone())
        .await;
    install_test_runtime(&app, &session_id).await;

    // Cancel up front; the loop's top-of-iteration check bails
    // before issuing a provider request.
    let cancel_token = CancellationToken::new();
    cancel_token.cancel();

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    let result = run_turn_with_options(
        &TurnSetup {
            cancel: cancel_token,
            hooks: app.get_runtime(&session_id).await.unwrap().host.clone(),
            ..test_turn_setup(
                app.providers.default_slot().await.provider,
                app.tools(),
                scratch_dir(),
                "claude-sonnet-4-5".into(),
                app.get_runtime(&session_id).await.unwrap().engine.clone(),
                "regular".into(),
            )
        },
        &mut *session_handle.lock().await,
        app.store().as_ref(),
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await;
    assert!(result.is_ok(), "cancel should yield Ok(()), got {result:?}");
    let sess = session_handle.lock().await;
    assert!(
        sess.messages.is_empty(),
        "no messages should have been written"
    );
}

/// (1) Happy path. A user message yields an assistant text block plus a
/// `read_file` tool_use (auto-allowed in "regular" mode via
/// `rule.allow-read-file`); the loop runs the tool, records the
/// tool_result, the model then ends the turn, and the whole transcript is
/// persisted to the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_loop_happy_path_runs_tool_and_persists_transcript() {
    use rb_agent::turn::{RunTurnOptions, run_turn_with_options};
    use rb_providers::{ProviderEvent, StopReason};
    use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
    use std::sync::atomic::{AtomicU32, Ordering};

    // First turn: assistant prose + a read_file tool_use. Second turn
    // (after the tool_result returns): a closing text + EndTurn.
    #[derive(Clone)]
    struct TextThenReadProvider {
        calls: Arc<AtomicU32>,
    }
    #[async_trait::async_trait]
    impl Provider for TextThenReadProvider {
        async fn send(
            &self,
            _: rb_providers::ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let _ = tx.send(Ok(ProviderEvent::MessageStart));
            if call == 0 {
                let _ = tx.send(Ok(ProviderEvent::TextDelta {
                    text: "reading the note".to_string(),
                }));
                let id = "call-read".to_string();
                let _ = tx.send(Ok(ProviderEvent::ToolUseStart {
                    id: id.clone(),
                    name: "read_file".to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
                    id: id.clone(),
                    partial_json: serde_json::json!({ "path": "note.txt" }).to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::ToolUseStop { id }));
                let _ = tx.send(Ok(ProviderEvent::MessageStop {
                    stop_reason: StopReason::ToolUse,
                    usage: None,
                }));
            } else {
                let _ = tx.send(Ok(ProviderEvent::TextDelta {
                    text: "all done".to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::MessageStop {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                }));
            }
            Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
        }
    }

    // A working dir holding the file the model will read.
    let work = TestDir::new();
    let work = std::fs::canonicalize(&work).expect("canonicalize");
    std::fs::write(work.join("note.txt"), "hello loop").expect("seed note");

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let calls = Arc::new(AtomicU32::new(0));
    {
        app.providers
            .set_default_provider(Arc::new(TextThenReadProvider {
                calls: calls.clone(),
            }))
            .await;
    }

    // Build the session with the user's input already in the transcript,
    // exactly as the daemon does before invoking the loop.
    let mut session = SessionRecord::new("anthropic", "claude-sonnet-4-5", &work.to_string_lossy());
    session
        .messages
        .push(TranscriptMessage::user_text("read note.txt"));
    let session_id = session.id.clone();
    let session_handle = Arc::new(Mutex::new(session));
    app.sessions
        .insert_record(session_id.clone(), session_handle.clone())
        .await;
    install_test_runtime(&app, &session_id).await;
    app.sessions
        .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
        .await;

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    run_turn_with_options(
        &test_turn_setup(
            app.providers.default_slot().await.provider,
            app.tools(),
            work.clone(),
            "claude-sonnet-4-5".into(),
            app.get_runtime(&session_id).await.unwrap().engine.clone(),
            "regular".into(),
        ),
        &mut *session_handle.lock().await,
        app.store().as_ref(),
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await
    .expect("run_turn_with_options");

    // The model was hit twice: once to request the tool, once to finish.
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "tool turn then closing turn"
    );

    let session = session_handle.lock().await;
    // Both assistant text blocks landed in the transcript.
    let assistant_text: String = session
        .messages
        .iter()
        .filter(|m| matches!(m.role, Role::Assistant))
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("|");
    assert!(
        assistant_text.contains("reading the note"),
        "first assistant text missing: {assistant_text}"
    );
    assert!(
        assistant_text.contains("all done"),
        "closing assistant text missing: {assistant_text}"
    );

    // The read_file tool ran and its result carries the file content.
    let read_result = session
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                output,
                is_error: false,
                tool_name: Some(n),
                ..
            } if n == "read_file" => Some(output.clone()),
            _ => None,
        });
    assert_eq!(
        read_result.as_deref(),
        Some("1\thello loop"),
        "tool_result must carry the file content"
    );
    drop(session);

    // ...and the turn was persisted: a fresh load reproduces it.
    let persisted = app
        .store()
        .load(&session_id)
        .await
        .expect("session persisted");
    let has_persisted_result = persisted
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .any(|b| matches!(b, ContentBlock::ToolResult { output, is_error: false, .. } if output == "1\thello loop"));
    assert!(
        has_persisted_result,
        "store must hold the tool_result after the turn"
    );
    let persisted_assistants = persisted
        .messages
        .iter()
        .filter(|m| matches!(m.role, Role::Assistant))
        .count();
    assert_eq!(persisted_assistants, 2, "both assistant turns persisted");
}

/// (2) Cancellation mid-turn. The provider streams a little prose then
/// stalls (never sends MessageStop); a cancel fires while the turn is
/// mid-stream. The loop must flush the partial assistant text, append a
/// system cancel notice, and return Ok — leaving a valid transcript.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_loop_cancel_midstream_flushes_partial_text_and_notice() {
    use rb_agent::turn::{RunTurnOptions, run_turn_with_options};
    use rb_providers::ProviderEvent;
    use rb_schema::transcript::{ContentBlock, Role};

    // Keep the stream pending after its first text without a detached timer.
    struct StallingProvider;
    #[async_trait::async_trait]
    impl Provider for StallingProvider {
        async fn send(
            &self,
            _: rb_providers::ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            use futures_util::StreamExt;
            Ok(Box::pin(
                futures_util::stream::iter([
                    Ok(ProviderEvent::MessageStart),
                    Ok(ProviderEvent::TextDelta {
                        text: "partial answer".to_string(),
                    }),
                ])
                .chain(futures_util::stream::pending()),
            ))
        }
    }

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    {
        app.providers
            .set_default_provider(Arc::new(StallingProvider))
            .await;
    }
    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let session_id = session.id.clone();
    let session_handle = Arc::new(Mutex::new(session));
    app.sessions
        .insert_record(session_id.clone(), session_handle.clone())
        .await;
    install_test_runtime(&app, &session_id).await;
    app.sessions
        .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
        .await;

    // Cancel only after text was processed, not before a busy runtime starts it.
    let cancel_token = CancellationToken::new();
    let cancel_for_task = cancel_token.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    let cancellation = tokio::spawn(async move {
        let observed = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = rx.recv().await {
                if matches!(event, ServerEvent::AssistantTextDelta { .. }) {
                    cancel_for_task.cancel();
                    return;
                }
            }
            panic!("stream ended before text arrived");
        })
        .await;
        cancel_for_task.cancel();
        observed.expect("stream must produce text before cancellation");
    });
    let result = run_turn_with_options(
        &TurnSetup {
            cancel: cancel_token,
            hooks: app.get_runtime(&session_id).await.unwrap().host.clone(),
            ..test_turn_setup(
                app.providers.default_slot().await.provider,
                app.tools(),
                scratch_dir(),
                "claude-sonnet-4-5".into(),
                app.get_runtime(&session_id).await.unwrap().engine.clone(),
                "regular".into(),
            )
        },
        &mut *session_handle.lock().await,
        app.store().as_ref(),
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await;
    assert!(
        result.is_ok(),
        "a cancelled turn still returns Ok: {result:?}"
    );
    cancellation.await.expect("cancellation observer completed");

    let session = session_handle.lock().await;
    // Partial assistant text was flushed and saved.
    let has_partial = session.messages.iter().any(|m| {
        matches!(m.role, Role::Assistant)
            && m.content.iter().any(
                |b| matches!(b, ContentBlock::Text { text } if text.contains("partial answer")),
            )
    });
    assert!(
        has_partial,
        "partial streamed text must be flushed when cancelled mid-stream"
    );
    // A system cancel notice marks where the turn was cut.
    let has_notice = session.messages.iter().any(|m| {
        matches!(m.role, Role::System)
            && m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text.contains("cancelled")))
    });
    assert!(has_notice, "cancel must append a system notice");
}

/// (3) Permission hold + approval. A shell tool_use in "regular" mode is
/// asked about (`rule.ask-shell`): the loop pauses without running the tool
/// and returns the ask, which the engine stashes as a pending approval and
/// announces in a BatchApprovalRequested.
/// Approving via `handle_batch_approval` runs the held shell call and
/// continues the turn to completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_loop_holds_for_approval_then_runs_on_approve() {
    use rb_agent::turn::{RunTurnOptions, run_turn_with_options};
    use rb_providers::{ProviderEvent, StopReason};
    use rb_schema::transcript::ContentBlock;
    use std::sync::atomic::{AtomicU32, Ordering};

    // call 0: a shell tool_use (which "regular" asks about). call 1 (the
    // post-approval continuation): a closing EndTurn.
    #[derive(Clone)]
    struct ShellAskProvider {
        calls: Arc<AtomicU32>,
    }
    #[async_trait::async_trait]
    impl Provider for ShellAskProvider {
        async fn send(
            &self,
            _: rb_providers::ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let _ = tx.send(Ok(ProviderEvent::MessageStart));
            if call == 0 {
                let id = "call-shell".to_string();
                let _ = tx.send(Ok(ProviderEvent::ToolUseStart {
                    id: id.clone(),
                    name: "shell".to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
                    id: id.clone(),
                    partial_json: serde_json::json!({ "command": "echo approved" }).to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::ToolUseStop { id }));
                let _ = tx.send(Ok(ProviderEvent::MessageStop {
                    stop_reason: StopReason::ToolUse,
                    usage: None,
                }));
            } else {
                let _ = tx.send(Ok(ProviderEvent::TextDelta {
                    text: "finished".to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::MessageStop {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                }));
            }
            Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
        }
    }

    let work = TestDir::new();
    let work = std::fs::canonicalize(&work).expect("canonicalize");

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let calls = Arc::new(AtomicU32::new(0));
    {
        app.providers
            .set_default_provider(Arc::new(ShellAskProvider {
                calls: calls.clone(),
            }))
            .await;
    }

    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", &work.to_string_lossy());
    let session_id = session.id.clone();
    let session_handle = Arc::new(Mutex::new(session));
    app.sessions
        .insert_record(session_id.clone(), session_handle.clone())
        .await;
    install_test_runtime(&app, &session_id).await;
    app.sessions
        .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
        .await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let outcome = run_turn_with_options(
        &test_turn_setup(
            app.providers.default_slot().await.provider,
            app.tools(),
            work.clone(),
            "claude-sonnet-4-5".into(),
            app.get_runtime(&session_id).await.unwrap().engine.clone(),
            "regular".into(),
        ),
        &mut *session_handle.lock().await,
        app.store().as_ref(),
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await
    .expect("run_turn_with_options");
    assert!(
        matches!(outcome, TurnOutcome::AwaitingApproval { .. }),
        "the turn pauses for approval: {outcome:?}"
    );
    // What the engine does with the paused turn: stash and announce it.
    let announced = app.record_turn_outcome(&session_id, outcome).await;

    // The turn paused at the approval boundary: the provider was hit once,
    // and a BatchApprovalRequested carrying our shell call was emitted.
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "turn must pause before continuing"
    );
    let mut approval_id = None;
    for event in std::iter::from_fn(|| rx.try_recv().ok()).chain(announced) {
        if let ServerEvent::BatchApprovalRequested { items, .. } = &event {
            assert_eq!(items.len(), 1, "one shell call awaiting approval");
            approval_id = Some(items[0].approval_id.clone());
        }
    }
    let approval_id =
        approval_id.expect("loop must emit BatchApprovalRequested for the shell call");
    assert!(
        app.pending_approvals()
            .lock()
            .await
            .contains_key(&approval_id),
        "the pending approval must be stashed keyed by the emitted id"
    );
    // No shell tool_result yet — nothing ran before approval.
    {
        let s = session_handle.lock().await;
        let ran = s.messages.iter().flat_map(|m| m.content.iter()).any(
            |b| matches!(b, ContentBlock::ToolResult { tool_name: Some(n), .. } if n == "shell"),
        );
        assert!(!ran, "shell must not run before approval");
    }

    // Approve: the continuation runs the held shell call and finishes.
    let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
    let decisions =
        std::collections::HashMap::from([(approval_id, rb_ipc::ApprovalDecision::approve_once())]);
    app.clone()
        .handle_batch_approval(
            &session_id,
            decisions,
            Vec::new(),
            tx2,
            CancellationToken::new(),
        )
        .await
        .expect("handle_batch_approval");

    let s = session_handle.lock().await;
    let shell_output = s
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                output,
                is_error: false,
                tool_name: Some(n),
                ..
            } if n == "shell" => Some(output.clone()),
            _ => None,
        });
    let shell_output = shell_output.expect("approved shell must produce a tool_result");
    assert!(
        shell_output.contains("approved"),
        "shell ran the approved command; output was: {shell_output}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "turn continued (second provider call) after approval"
    );
}

/// (4) Spawn dispatch + result merge. The model emits a single `spawn`
/// tool_use; the spawn tool returns a recognizable output, and
/// the loop must merge it back as a tool_result keyed to the model's
/// tool_use id, then continue to the closing turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_loop_spawn_result_merges_into_tool_result() {
    use rb_agent::turn::{RunTurnOptions, run_turn_with_options};
    use rb_providers::{ProviderEvent, StopReason};
    use rb_schema::transcript::ContentBlock;
    use std::sync::atomic::{AtomicU32, Ordering};

    // call 0: a single spawn tool_use; call 1: end the turn.
    #[derive(Clone)]
    struct SpawnThenDoneProvider {
        calls: Arc<AtomicU32>,
    }
    #[async_trait::async_trait]
    impl Provider for SpawnThenDoneProvider {
        async fn send(
            &self,
            _: rb_providers::ProviderRequest,
        ) -> Result<rb_providers::ProviderEventStream> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let _ = tx.send(Ok(ProviderEvent::MessageStart));
            if call == 0 {
                let id = "call-spawn".to_string();
                let _ = tx.send(Ok(ProviderEvent::ToolUseStart {
                    id: id.clone(),
                    name: "spawn".to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
                    id: id.clone(),
                    partial_json:
                        serde_json::json!({ "agent": "explore", "task": "scout the repo" })
                            .to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::ToolUseStop { id }));
                let _ = tx.send(Ok(ProviderEvent::MessageStop {
                    stop_reason: StopReason::ToolUse,
                    usage: None,
                }));
            } else {
                let _ = tx.send(Ok(ProviderEvent::TextDelta {
                    text: "summarized".to_string(),
                }));
                let _ = tx.send(Ok(ProviderEvent::MessageStop {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                }));
            }
            Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
        }
    }

    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let calls = Arc::new(AtomicU32::new(0));
    {
        app.providers
            .set_default_provider(Arc::new(SpawnThenDoneProvider {
                calls: calls.clone(),
            }))
            .await;
    }
    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let session_id = session.id.clone();
    let session_handle = Arc::new(Mutex::new(session));
    app.sessions
        .insert_record(session_id.clone(), session_handle.clone())
        .await;
    install_test_runtime(&app, &session_id).await;
    app.sessions
        .insert_bus(session_id.clone(), Arc::new(SessionBus::new(&session_id)))
        .await;

    // A spawn tool that echoes the task into its output so we can prove the
    // right call reached it and the result merged verbatim.
    let tools = tools_with_fake_spawn(&app, |input| async move {
        rb_tools::ToolOutput::ok(format!(
            "scouted: {}",
            input["task"].as_str().unwrap_or_default()
        ))
    });

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    run_turn_with_options(
        &TurnSetup {
            hooks: app.get_runtime(&session_id).await.unwrap().host.clone(),
            ..test_turn_setup(
                app.providers.default_slot().await.provider,
                tools,
                scratch_dir(),
                "claude-sonnet-4-5".into(),
                app.get_runtime(&session_id).await.unwrap().engine.clone(),
                "regular".into(),
            )
        },
        &mut *session_handle.lock().await,
        app.store().as_ref(),
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await
    .expect("run_turn_with_options");

    // Two provider calls: the spawn turn, then the closing turn.
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // The spawn's output merged into a tool_result keyed to the spawn id.
    let session = session_handle.lock().await;
    let merged = session
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                output,
                is_error: false,
                tool_name: Some(n),
                ..
            } if n == "spawn" => Some((tool_use_id.clone(), output.clone())),
            _ => None,
        });
    let (tool_use_id, output) = merged.expect("spawn must merge a tool_result");
    assert_eq!(
        tool_use_id, "call-spawn",
        "result keyed to the model's tool_use id"
    );
    assert_eq!(
        output, "scouted: scout the repo",
        "spawn output merged verbatim into the tool_result"
    );
    drop(session);

    // And a ToolExecuted event was surfaced for the completed spawn.
    let mut saw_executed = false;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::ToolExecuted { tool, result, .. } = &event
            && tool == "spawn"
            && result == "scouted: scout the repo"
        {
            saw_executed = true;
        }
    }
    assert!(saw_executed, "spawn completion must emit ToolExecuted");
}
