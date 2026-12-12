//! The session's tools served to an MCP client: what is offered, how a call
//! is judged, how a call that asks is answered, and what reaches the
//! transcript.

use super::*;
use crate::testing::{FnProvider, fake_config, test_session, text};
use rb_agent::session::transcript::open_tool_calls;
use rb_ipc::ServerMessage;
use serde_json::json;
use std::sync::Mutex as StdMutex;

/// A session in `mode` whose provider is never asked.
async fn session(mode: &str) -> crate::testing::TestSession {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, mode, "").await;
    std::fs::write(s.work.join("note.txt"), "hello").expect("seed note");
    s
}

/// A client attached to the session: what the bus sends it, as events.
struct Watcher {
    rx: tokio::sync::mpsc::UnboundedReceiver<Arc<ServerMessage>>,
    seen: Vec<ServerEvent>,
    handle: bus::AttachHandle,
}

impl Watcher {
    async fn attach(s: &crate::testing::TestSession) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let bus = s.app.get_bus(&s.id).await.expect("bus");
        let handle = bus.attach(tx);
        Self {
            rx,
            seen: Vec::new(),
            handle,
        }
    }

    fn pump(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            self.seen.extend(message.to_server_events());
        }
    }

    /// The approval request the session sent, once it has.
    async fn approval(&mut self) -> rb_ipc::BatchApprovalItem {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.pump();
            let found = self.seen.iter().find_map(|event| match event {
                ServerEvent::BatchApprovalRequested { items, .. } => items.first().cloned(),
                _ => None,
            });
            if let Some(item) = found {
                return item;
            }
            assert!(Instant::now() < deadline, "no approval was requested");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The items of the approval events the session sent, once `count` of
    /// them arrived.
    async fn approvals(&mut self, count: usize) -> Vec<rb_ipc::BatchApprovalItem> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.pump();
            let items: Vec<_> = self
                .seen
                .iter()
                .filter_map(|event| match event {
                    ServerEvent::BatchApprovalRequested { items, .. } => Some(items.clone()),
                    _ => None,
                })
                .flatten()
                .collect();
            if items.len() >= count {
                return items;
            }
            assert!(Instant::now() < deadline, "{count} approvals not requested");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn infos(&mut self) -> Vec<String> {
        self.pump();
        self.seen
            .iter()
            .filter_map(|event| match event {
                ServerEvent::Info { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }
}

fn call(name: &str, arguments: serde_json::Value) -> ServedCall {
    ServedCall {
        name: name.to_string(),
        arguments,
        tool_use_id: None,
    }
}

type Progress = Arc<StdMutex<Vec<String>>>;

fn progress() -> (Progress, rb_mcp::server::ProgressSink) {
    let log: Progress = Arc::default();
    let sink = log.clone();
    (
        log,
        Arc::new(move |message| sink.lock().unwrap().push(message)),
    )
}

async fn run(s: &crate::testing::TestSession, call: ServedCall) -> Result<ServedEnd> {
    let (_, sink) = progress();
    s.app
        .call_served_tool(&s.id, call, CancellationToken::new(), sink)
        .await
}

fn done(end: ServedEnd) -> (String, bool) {
    match end {
        ServedEnd::Done { text, is_error, .. } => (text, is_error),
        other => panic!("not done: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_served_tools_are_the_sessions_without_the_ones_that_need_the_turn_loop() {
    let s = session("regular").await;
    let tools = s.app.list_served_tools(&s.id).await.expect("tools");
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    for expected in [
        "read_file",
        "edit_file",
        "shell",
        "grep",
        "glob",
        "write_file",
    ] {
        assert!(names.contains(&expected), "{expected} in {names:?}");
    }
    assert!(!names.contains(&"exit_plan"), "{names:?}");

    // The config narrows the list to the names it gives.
    std::fs::write(
        s.app.paths.config_dir.join("init.lua"),
        "rb.opt.mcp = { serve = { tools = { 'read_file', 'grep', 'no_such_tool' } } }",
    )
    .unwrap();
    s.app.reload_permissions(&s.id).await.unwrap();
    let tools = s.app.list_served_tools(&s.id).await.expect("tools");
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["grep", "read_file"]);
    // A tool outside the list is as unknown as one that does not exist.
    let end = run(&s, call("shell", json!({"command": "true"})))
        .await
        .expect("call");
    assert_eq!(end, ServedEnd::UnknownTool);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_allowed_call_runs_and_leaves_the_transcript_alone() {
    let s = session("regular").await;
    let mut watcher = Watcher::attach(&s).await;

    let end = run(&s, call("read_file", json!({"path": "note.txt"})))
        .await
        .expect("call");

    assert_eq!(done(end), ("1\thello".to_string(), false));
    assert!(
        s.handle.lock().await.messages.is_empty(),
        "no transcript entry for a call the transcript never made"
    );
    assert_eq!(
        watcher.infos(),
        ["An MCP client called read_file."],
        "the session's clients are told"
    );
    assert_eq!(
        s.hook_lines()
            .iter()
            .filter(|l| l.contains("read_file"))
            .count(),
        2,
        "tool.call and tool.result fire: {:?}",
        s.hook_lines()
    );
}

/// A served `read_file` of a picture answers the MCP client with the picture,
/// as the session would send a model: stored by hash, shrunk to the
/// provider's edge, never the original.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_served_call_that_returns_a_picture_answers_with_its_bytes() {
    let s = session("regular").await;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(16, 8))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    std::fs::write(s.work.join("shot.png"), &png).unwrap();

    let end = run(&s, call("read_file", json!({"path": "shot.png"})))
        .await
        .expect("call");

    let ServedEnd::Done {
        text,
        is_error,
        images,
    } = end
    else {
        panic!("not done");
    };
    assert!(!is_error, "{text}");
    assert!(text.contains("The picture is attached"), "{text}");
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].media_type, "image/png");
    assert_eq!(images[0].data, png);
    assert_eq!(images[0].name.as_deref(), Some("shot.png"));
    // The session kept the blob the client was sent.
    let record = s.handle.lock().await.clone();
    let blobs = s.app.store.blob_dir_of(&record);
    assert_eq!(std::fs::read_dir(blobs).unwrap().count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_tools_and_bad_arguments_are_not_results() {
    let s = session("regular").await;
    assert_eq!(
        run(&s, call("nope", json!({}))).await.unwrap(),
        ServedEnd::UnknownTool
    );
    assert!(matches!(
        run(&s, call("read_file", json!("a.rs"))).await.unwrap(),
        ServedEnd::BadArguments(_)
    ));
    // No arguments at all is an empty object: the tool says what is missing.
    let (text, is_error) = done(
        run(&s, call("read_file", serde_json::Value::Null))
            .await
            .unwrap(),
    );
    assert!(is_error, "{text}");
    // A session that is not open is an error of the host, not of the call.
    let (_, sink) = progress();
    assert!(
        s.app
            .call_served_tool(
                "gone",
                call("read_file", json!({})),
                CancellationToken::new(),
                sink
            )
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_call_ends_with_the_policys_reason() {
    let s = session("plan").await;
    let (text, is_error) = done(
        run(&s, call("shell", json!({"command": "touch ran.marker"})))
            .await
            .unwrap(),
    );
    assert!(is_error);
    assert!(!text.is_empty(), "the reason is the result");
    assert!(!s.work.join("ran.marker").exists(), "the call never ran");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_asks_with_no_one_attached_is_denied_and_does_not_wait() {
    let s = session("regular").await;
    let (text, is_error) = done(
        run(&s, call("shell", json!({"command": "touch ran.marker"})))
            .await
            .unwrap(),
    );
    assert!(is_error);
    assert!(text.contains("no one is present"), "{text}");
    assert!(!s.work.join("ran.marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_denies_asks_denies_without_asking_anyone() {
    let s = session("regular").await;
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    runtime.set_ask_policy(AskPolicy::Deny);
    let mut watcher = Watcher::attach(&s).await;
    let (text, is_error) = done(
        run(&s, call("shell", json!({"command": "touch ran.marker"})))
            .await
            .unwrap(),
    );
    assert!(is_error && text.contains("no one is present"), "{text}");
    watcher.pump();
    assert!(
        !watcher
            .seen
            .iter()
            .any(|e| matches!(e, ServerEvent::BatchApprovalRequested { .. })),
        "nothing was asked"
    );
}

/// Start a served call of `shell` that asks, and wait until the watcher is
/// shown the approval. Returns the call's task, its progress log and the
/// approval id.
async fn asked(
    s: &crate::testing::TestSession,
    watcher: &mut Watcher,
    command: &str,
    cancel: CancellationToken,
) -> (tokio::task::JoinHandle<Result<ServedEnd>>, Progress, String) {
    let (log, sink) = progress();
    let app = s.app.clone();
    let id = s.id.clone();
    let command = command.to_string();
    let task = tokio::spawn(async move {
        app.call_served_tool(
            &id,
            call("shell", json!({"command": command})),
            cancel,
            sink,
        )
        .await
    });
    let item = watcher.approval().await;
    assert_eq!(item.tool_name, "shell");
    assert_eq!(item.args["command"], command_of(&item));
    (task, log, item.approval_id)
}

fn command_of(item: &rb_ipc::BatchApprovalItem) -> String {
    item.args["command"].as_str().unwrap().to_string()
}

async fn answer(s: &crate::testing::TestSession, approval_id: &str, decision: ApprovalDecision) {
    let mut decisions = HashMap::from([(approval_id.to_string(), decision)]);
    let handled = s
        .app
        .answer_served_approvals(&s.id, &mut decisions)
        .await
        .unwrap();
    assert_eq!(handled, 1);
    assert!(decisions.is_empty(), "nothing is left for a paused turn");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_from_an_attached_client_completes_the_call() {
    let s = session("regular").await;
    let mut watcher = Watcher::attach(&s).await;
    let (task, log, approval_id) = asked(
        &s,
        &mut watcher,
        "touch ran.marker",
        CancellationToken::new(),
    )
    .await;

    assert!(!s.work.join("ran.marker").exists(), "held until answered");
    assert_eq!(
        s.pending_approval_count().await,
        0,
        "no turn is paused: the call is held in the request"
    );
    assert_eq!(*log.lock().unwrap(), ["waiting for approval of shell"]);

    answer(&s, &approval_id, ApprovalDecision::approve_once()).await;
    let (text, is_error) = done(task.await.unwrap().unwrap());

    assert!(!is_error, "{text}");
    assert!(s.work.join("ran.marker").exists(), "the call ran");
    let hooks = s.hook_lines();
    assert!(
        hooks.iter().any(|l| l.starts_with("tool.call shell")),
        "{hooks:?}"
    );
    assert!(
        hooks.iter().any(|l| l.starts_with("tool.result shell")),
        "{hooks:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denial_from_the_client_is_the_result_with_its_reason() {
    let s = session("regular").await;
    let mut watcher = Watcher::attach(&s).await;
    let (task, _, approval_id) = asked(
        &s,
        &mut watcher,
        "touch ran.marker",
        CancellationToken::new(),
    )
    .await;

    answer(
        &s,
        &approval_id,
        ApprovalDecision::deny_with_reason("use the staging box"),
    )
    .await;
    let (text, is_error) = done(task.await.unwrap().unwrap());

    assert!(is_error);
    assert!(text.contains("denied by the user"), "{text}");
    assert!(text.contains("use the staging box"), "{text}");
    assert!(!s.work.join("ran.marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_answer_becomes_a_standing_allow_for_the_next_call() {
    let s = session("regular").await;
    let mut watcher = Watcher::attach(&s).await;
    let (task, _, approval_id) = asked(
        &s,
        &mut watcher,
        "touch first.marker",
        CancellationToken::new(),
    )
    .await;
    let decision = ApprovalDecision {
        scope: rb_ipc::ApprovalScope::Session,
        ..ApprovalDecision::approve_once()
    };
    answer(&s, &approval_id, decision).await;
    done(task.await.unwrap().unwrap());

    // The same command now runs without anyone being asked.
    let (text, is_error) = done(
        run(&s, call("shell", json!({"command": "touch first.marker"})))
            .await
            .unwrap(),
    );
    assert!(!is_error, "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_call_that_waits_withdraws_the_approval() {
    let s = session("regular").await;
    let mut watcher = Watcher::attach(&s).await;
    let cancel = CancellationToken::new();
    let (task, _, approval_id) = asked(&s, &mut watcher, "touch ran.marker", cancel.clone()).await;

    cancel.cancel();
    let (text, is_error) = done(task.await.unwrap().unwrap());

    assert!(is_error && text.contains("cancelled"), "{text}");
    watcher.pump();
    assert!(
        watcher.seen.iter().any(|event| matches!(
            event, ServerEvent::BatchApprovalResolved { approval_ids, .. }
                if approval_ids.contains(&approval_id)
        )),
        "the clients remove the withdrawn card by id"
    );
    // The answer comes too late: no call waits for it.
    let mut decisions = HashMap::from([(approval_id, ApprovalDecision::approve_once())]);
    assert_eq!(
        s.app
            .answer_served_approvals(&s.id, &mut decisions)
            .await
            .unwrap(),
        0
    );
    assert_eq!(decisions.len(), 1, "it is left for a paused turn to refuse");
    assert!(!s.work.join("ran.marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_client_leaving_denies_the_call_that_waits() {
    let s = session("regular").await;
    let mut watcher = Watcher::attach(&s).await;
    let (task, _, _) = asked(
        &s,
        &mut watcher,
        "touch ran.marker",
        CancellationToken::new(),
    )
    .await;

    let bus = s.app.get_bus(&s.id).await.unwrap();
    bus.detach(watcher.handle.client_id);
    let (text, is_error) = done(task.await.unwrap().unwrap());

    assert!(is_error && text.contains("no client"), "{text}");
    assert!(!s.work.join("ran.marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_for_an_open_tool_use_records_its_result_under_that_id() {
    let s = session("regular").await;
    s.handle.lock().await.messages.push(TranscriptMessage::new(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "toolu_01".to_string(),
            name: "mcp__rb__read_file".to_string(),
            input: json!({"path": "note.txt"}),
            preview: None,
        }],
    ));
    let mut watcher = Watcher::attach(&s).await;
    let mut joined = call("read_file", json!({"path": "note.txt"}));
    joined.tool_use_id = Some("toolu_01".to_string());

    let end = run(&s, joined).await.expect("call");

    assert_eq!(done(end), ("1\thello".to_string(), false));
    assert_eq!(
        s.result_of("toolu_01").await,
        ("1\thello".to_string(), false)
    );
    assert!(open_tool_calls(&s.handle.lock().await.messages).is_empty());
    assert!(
        watcher.infos().is_empty(),
        "the transcript shows it, so there is no notice"
    );
    // A second call under the id finds it answered, and records nothing.
    let mut again = call("read_file", json!({"path": "note.txt"}));
    again.tool_use_id = Some("toolu_01".to_string());
    run(&s, again).await.expect("call");
    assert_eq!(s.results_of("toolu_01").await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_that_are_not_for_served_calls_stay_in_the_batch() {
    let s = session("regular").await;
    let mut decisions = HashMap::from([("other".to_string(), ApprovalDecision::approve_once())]);
    assert_eq!(
        s.app
            .answer_served_approvals(&s.id, &mut decisions)
            .await
            .unwrap(),
        0
    );
    assert_eq!(decisions.len(), 1);
    assert!(!s.app.has_served_approvals(&s.id, &decisions).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_engine_host_serves_the_same_calls() {
    use rb_mcp::server::{BindingId, CallCtx, CallFailure, ToolHost};
    let s = session("regular").await;
    let host = s.app.tool_host();
    let binding = BindingId::new(&s.id);

    let tools = host.list_tools(&binding).await.expect("tools");
    assert!(tools.iter().any(|t| t.name == "read_file"));

    let (_, sink) = progress();
    let ctx = |sink: &rb_mcp::server::ProgressSink| CallCtx {
        tool_use_id: None,
        cancel: CancellationToken::new(),
        progress: sink.clone(),
    };
    let output = host
        .call_tool(
            &binding,
            "read_file",
            json!({"path": "note.txt"}),
            ctx(&sink),
        )
        .await
        .expect("a result");
    assert_eq!(output.text, "1\thello");
    assert_eq!(
        host.call_tool(&binding, "nope", json!({}), ctx(&sink))
            .await
            .unwrap_err(),
        CallFailure::UnknownTool
    );
    assert!(matches!(
        host.call_tool(&BindingId::new("gone"), "read_file", json!({}), ctx(&sink))
            .await
            .unwrap_err(),
        CallFailure::Failed(_)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listing_the_tools_does_not_wait_for_a_turn_that_holds_the_session() {
    let s = session("regular").await;
    // A running turn holds the session for as long as it lasts.
    let turn = s.handle.lock().await;
    let tools = tokio::time::timeout(Duration::from_secs(5), s.app.list_served_tools(&s.id))
        .await
        .expect("the list waited for the turn")
        .expect("tools");
    assert!(tools.iter().any(|t| t.name == "read_file"));
    drop(turn);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_served_call_starts_no_work_for_the_sessions_model_to_hear_of() {
    let s = session("regular").await;
    let tools = s.app.list_served_tools(&s.id).await.expect("tools");
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    for hidden in [
        "job_output",
        "job_kill",
        "spawn_cancel",
        "wait",
        "monitor_register",
        "monitor_list",
        "monitor_cancel",
    ] {
        assert!(!names.contains(&hidden), "{hidden} in {names:?}");
    }
    let end = run(&s, call("monitor_register", json!({"command": "true"})))
        .await
        .expect("call");
    assert_eq!(end, ServedEnd::UnknownTool, "a hidden tool is unknown");

    // With the asks allowed, a background command is refused: no job exists
    // whose end could wake the session.
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    runtime.set_ask_policy(AskPolicy::Allow);
    let (text, is_error) = done(
        run(
            &s,
            call(
                "shell",
                json!({"command": "sleep 30", "run_in_background": true}),
            ),
        )
        .await
        .unwrap(),
    );
    assert!(is_error, "{text}");
    assert!(text.contains("not available"), "{text}");
    assert!(s.app.job_snapshot(&s.id).is_empty(), "no job was made");
}

fn event_items(event: &ServerEvent) -> Vec<(String, bool)> {
    match event {
        ServerEvent::BatchApprovalRequested { items, .. } => items
            .iter()
            .map(|item| (item.approval_id.clone(), item.served))
            .collect(),
        other => panic!("not an approval event: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_attaches_later_is_shown_every_approval_that_waits_in_the_order_asked() {
    let s = session("regular").await;
    assert!(s.app.served_approvals_event(&s.id).await.is_none());
    let mut watcher = Watcher::attach(&s).await;
    let mut calls = Vec::new();
    for command in ["touch first.marker", "touch second.marker"] {
        let app = s.app.clone();
        let id = s.id.clone();
        calls.push(tokio::spawn(async move {
            let (_, sink) = progress();
            app.call_served_tool(
                &id,
                call("shell", json!({ "command": command })),
                CancellationToken::new(),
                sink,
            )
            .await
        }));
        // One at a time, so the order they were asked in is known.
        watcher.approvals(calls.len()).await;
    }
    let live: Vec<_> = watcher
        .seen
        .iter()
        .filter(|event| matches!(event, ServerEvent::BatchApprovalRequested { .. }))
        .flat_map(event_items)
        .collect();
    assert_eq!(live.len(), 2, "served items add to the cards: {live:?}");
    assert!(live.iter().all(|(_, served)| *served));
    let (first_id, second_id) = (live[0].0.clone(), live[1].0.clone());
    let mut calls = calls.into_iter();
    let (first, second) = (calls.next().unwrap(), calls.next().unwrap());

    let shown = s.app.served_approvals_event(&s.id).await.expect("shown");
    assert_eq!(
        event_items(&shown),
        [(first_id.clone(), true), (second_id.clone(), true)]
    );
    assert!(
        s.app.served_approvals_event("other").await.is_none(),
        "another session's calls are not this one's"
    );

    answer(&s, &first_id, ApprovalDecision::approve_once()).await;
    done(first.await.unwrap().unwrap());
    let shown = s.app.served_approvals_event(&s.id).await.expect("shown");
    assert_eq!(event_items(&shown), [(second_id.clone(), true)]);

    answer(&s, &second_id, ApprovalDecision::deny()).await;
    done(second.await.unwrap().unwrap());
    assert!(s.app.served_approvals_event(&s.id).await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_for_a_call_that_ended_is_dropped_with_the_ones_that_were_taken() {
    let s = session("regular").await;
    let mut decisions = HashMap::from([
        ("gone".to_string(), ApprovalDecision::approve_once()),
        ("paused".to_string(), ApprovalDecision::approve_once()),
    ]);
    s.app.pending_approvals().lock().await.insert(
        "paused".to_string(),
        PendingApproval {
            session_id: s.id.clone(),
            standing: true,
            tool_use_id: "tu".to_string(),
            tool_name: "shell".to_string(),
            args: json!({}),
            tool_asked: true,
            scope: Vec::new(),
            settled: Vec::new(),
            turn: None,
        },
    );
    s.app.retain_pending_decisions(&s.id, &mut decisions).await;
    assert_eq!(decisions.keys().collect::<Vec<_>>(), ["paused"]);
    s.app
        .retain_pending_decisions("other", &mut decisions)
        .await;
    assert!(
        decisions.is_empty(),
        "a pending approval of another session"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reloading_a_session_tells_the_clients_that_watch_its_tools() {
    use rb_mcp::server::{BindingId, ToolHost};
    let s = session("regular").await;
    let host = s.app.tool_host();
    let mut watching = host
        .tools_changed(&BindingId::new(&s.id))
        .expect("the engine says when the tools change");
    let elsewhere = host.tools_changed(&BindingId::new("other")).unwrap();
    assert!(!watching.has_changed().unwrap());

    s.app.reload_permissions(&s.id).await.expect("reload");

    tokio::time::timeout(Duration::from_secs(5), watching.changed())
        .await
        .expect("the reload is announced")
        .expect("the watch is open");
    assert!(
        !elsewhere.has_changed().unwrap(),
        "another session's clients hear nothing"
    );

    // A closed session has no tools to change: the watch ends.
    s.app.close_session(&s.id).await.expect("close");
    let ended = tokio::time::timeout(Duration::from_secs(5), watching.changed())
        .await
        .expect("the watch ends with the session");
    assert!(ended.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_modular_served_filter_reload_and_clear() {
    let s = session("regular").await;
    let config = &s.app.paths.config_dir;
    let init = config.join("init.lua");
    std::fs::write(&init, "rb.opt.mcp = {serve={tools={'read_file', 'grep'}}}\nrb.opt.mcp = {serve={tools={'read_file'}}}").unwrap();
    s.app.reload_permissions(&s.id).await.unwrap();
    let names = || async {
        s.app
            .list_served_tools(&s.id)
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names().await, ["read_file"]);
    assert_eq!(
        run(&s, call("shell", json!({"command":"true"})))
            .await
            .unwrap(),
        ServedEnd::UnknownTool
    );
    std::fs::write(
        &init,
        "rb.opt.mcp = {serve={tools={'shell'}}}\nrb.opt.mcp = {name_cap=2}",
    )
    .unwrap();
    s.app.reload_permissions(&s.id).await.unwrap();
    assert_eq!(
        names().await,
        ["shell"],
        "the line before the error applied, the one with the error did not"
    );
    std::fs::write(&init, "rb.opt.mcp = {serve={tools=rb.json.array({})}}").unwrap();
    s.app.reload_permissions(&s.id).await.unwrap();
    assert!(names().await.is_empty());
    std::fs::write(&init, "rb.opt.mcp = {serve={tools=rb.json.null}}").unwrap();
    s.app.reload_permissions(&s.id).await.unwrap();
    assert!(names().await.contains(&"read_file".into()));
    assert!(
        names().await.contains(&"shell".into()),
        "explicit null clears the allowlist"
    );
    std::fs::write(&init, "rb.opt.mcp = {connect_wait_ms=0}").unwrap();
    s.app.reload_permissions(&s.id).await.unwrap();
    let all = names().await;
    assert!(
        all.contains(&"read_file".into()) && all.contains(&"shell".into()),
        "with serve.tools unset every tool is served: {all:?}"
    );
    s.app.close_session(&s.id).await.unwrap();
}

/// A reviewer provider that fails the requests whose index `fails` lists
/// with a 429 and allows every other call.
struct FlakyReviewer {
    fails: Vec<usize>,
    calls: StdMutex<usize>,
}

#[async_trait::async_trait]
impl Provider for FlakyReviewer {
    async fn send(
        &self,
        _: rb_providers::ProviderRequest,
    ) -> anyhow::Result<rb_providers::ProviderEventStream> {
        let call = {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            *calls - 1
        };
        if self.fails.contains(&call) {
            let mut error = rb_providers::ProviderError::new(
                rb_providers::ProviderErrorKind::RateLimited,
                "rate limit reached (HTTP 429)",
            );
            error.status = Some(429);
            return Err(error.into());
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for event in text(r#"{"decision":"allow","reason":"requested"}"#) {
            let _ = tx.send(Ok(event));
        }
        Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
    }
}

/// An auto session served to an MCP client whose reviewer fails the
/// requests `fails` names, with the owner's intent admitted.
async fn flaky_auto_session(fails: &[usize]) -> (crate::testing::TestSession, Arc<FlakyReviewer>) {
    let reviewer = Arc::new(FlakyReviewer {
        fails: fails.to_vec(),
        calls: StdMutex::new(0),
    });
    // The reviewer resolves to the session's own provider.
    let s = test_session(
        fake_config(),
        reviewer.clone(),
        "auto",
        "rb.opt.permissions = {modes={auto={reviewer={provider='anthropic',model='claude-sonnet-4-5',max_attempts=1}}}}",
    )
    .await;
    let mut record = s.handle.lock().await;
    let message = TranscriptMessage::user_text("touch the markers");
    record.owner_inputs.push(rb_schema::session::OwnerInput {
        message_id: message.id.clone(),
        text: "touch the markers".into(),
    });
    record.messages.push(message);
    drop(record);
    (s, reviewer)
}

/// Serve `touch <marker>`: whether it ran, and the result text.
async fn touch(s: &crate::testing::TestSession, marker: &str) -> (bool, String) {
    let (text, _) = done(
        run(
            s,
            call("shell", json!({"command": format!("touch {marker}")})),
        )
        .await
        .unwrap(),
    );
    (s.work.join(marker).exists(), text)
}

/// Move the served circuit's opening back past its cooldown.
async fn cool_down(s: &crate::testing::TestSession) {
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    let circuit = runtime
        .tool_state
        .get::<rb_agent::auto::AutoCircuit>()
        .unwrap()
        .clone();
    circuit.backdate_for_test(rb_agent::auto::PROBE_COOLDOWN);
}

/// A served session's circuit is half-open, like a turn's: three failed
/// reviews open it, calls go to the owner unreviewed and say when the
/// reviewer is tried again, the first call after the cooldown probes, and a
/// probe the reviewer answers closes it. Before, one failure opened it for
/// the rest of the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_served_circuit_probes_after_its_cooldown_and_a_verdict_closes_it() {
    let (s, reviewer) = flaky_auto_session(&[0, 1, 2]).await;
    for marker in ["a", "b"] {
        let (ran, text) = touch(&s, marker).await;
        assert!(!ran);
        assert!(text.contains("Auto review unavailable: "), "{text}");
    }
    let (ran, text) = touch(&s, "c").await;
    assert!(!ran && text.contains("rate limiting"), "{text}");
    // Open: the reviewer is not asked.
    let (ran, text) = touch(&s, "d").await;
    assert!(!ran);
    assert!(
        text.contains(
            "Auto review skipped: the reviewer's provider failed (paused after 3 failed reviews in a row; retrying after 60\u{a0}s)"
        ),
        "{text}"
    );
    assert_eq!(*reviewer.calls.lock().unwrap(), 3);
    // The cooldown over: `e` probes, the reviewer allows, it runs.
    cool_down(&s).await;
    let (ran, text) = touch(&s, "e").await;
    assert!(ran, "the probe was reviewed and allowed: {text}");
    // Closed: `f` is reviewed as usual.
    let (ran, text) = touch(&s, "f").await;
    assert!(ran, "{text}");
    assert_eq!(*reviewer.calls.lock().unwrap(), 5);
}

/// A served probe that fails keeps the circuit open for another cooldown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_served_probe_keeps_the_circuit_open() {
    let (s, reviewer) = flaky_auto_session(&[0, 1, 2, 3]).await;
    for marker in ["a", "b", "c"] {
        assert!(!touch(&s, marker).await.0);
    }
    cool_down(&s).await;
    let (ran, text) = touch(&s, "d").await;
    assert!(!ran);
    assert!(
        text.contains("Auto review unavailable: "),
        "the probe failed: {text}"
    );
    let (ran, text) = touch(&s, "e").await;
    assert!(!ran);
    assert!(
        text.contains("paused after 4 failed reviews in a row; retrying after 60\u{a0}s"),
        "{text}"
    );
    assert_eq!(*reviewer.calls.lock().unwrap(), 4, "e was not reviewed");
}
