//! A child agent takes input as any session does: a message the tree's
//! owner sends it steers its running turn, waits for the turn to end, or
//! interrupts it, and a finished child runs again with one.

use super::*;
use rb_ipc::{Admission, Delivery};
use rb_providers::ProviderRequest;
use tokio::sync::Notify;

/// Holds the first request that carries `needle` until released, then
/// answers like the echo provider.
struct Held {
    needle: &'static str,
    armed: std::sync::atomic::AtomicBool,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl Provider for Held {
    async fn send(&self, request: ProviderRequest) -> Result<rb_providers::ProviderEventStream> {
        let carries = request
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(
                |block| matches!(block, ContentBlock::Text { text } if text.contains(self.needle)),
            );
        if carries && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        EchoProvider.send(request).await
    }
}

/// An engine whose first child request (the task "look") waits for
/// `release`, the parent ready, and a background child started and held in
/// its first turn. Returns the engine, the parent's id, the child's id and
/// the release.
async fn held_child() -> (Arc<Engine>, String, String, Arc<Notify>) {
    held_child_with_limit(None).await
}

async fn held_child_with_limit(limit: Option<u32>) -> (Arc<Engine>, String, String, Arc<Notify>) {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    app.providers
        .set_default_provider(Arc::new(Held {
            needle: "look",
            armed: true.into(),
            entered: entered.clone(),
            release: release.clone(),
        }))
        .await;
    let parent_id = parent_ready_to_spawn(&app, "explore-test").await;
    if let Some(max_turns) = limit {
        let runtime = app.get_runtime(&parent_id).await.unwrap();
        let registry = runtime.host.agents_registry();
        let mut agents = registry.lock().unwrap();
        let mut child = agents.get_agent("explore-test").unwrap().clone();
        child.limits.max_turns = Some(max_turns);
        agents.register_agent(child).unwrap();
    }
    let context = app.top_level_spawn_context(&parent_id).await.unwrap();
    let (child, _) = app
        .clone()
        .spawn_background(
            &context,
            SpawnRequest {
                write_refusals: Default::default(),
                parent_session_id: parent_id.clone(),
                agent: "explore-test".into(),
                task: "look".into(),
                cwd: scratch_dir(),
                title: Some("Look around".into()),
                mode_override: Some("dangerous".into()),
                provider_override: None,
                model_override: None,
                effort: None,
                surface: rb_agent::agents::SpawnSurface::Inline,
                workspace_roots: Vec::new(),
                parent_tool_use_id: None,
                output_schema: None,
                isolation: None,
            },
        )
        .await
        .expect("spawn_background");
    tokio::time::timeout(Duration::from_secs(20), entered.notified())
        .await
        .expect("the child's first request");
    (app, parent_id, child, release)
}

fn message(text: &str, delivery: Delivery, id: &str) -> crate::turns::Submission {
    crate::turns::Submission {
        content: text.to_string(),
        mentions: Vec::new(),
        images: Vec::new(),
        delivery,
        client_msg_id: id.to_string(),
    }
}

async fn run_ended(app: &Arc<Engine>, child: &str) {
    until("the child's run to end", || {
        app.spawns
            .view(child)
            .is_some_and(|run| run.outcome.is_some())
    })
    .await;
}

/// The child's session is busy inside the first provider call. Inspection
/// must not take its turn lock or depend on permission to start more children.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_can_read_a_running_child_even_after_disabling_spawns() {
    let (app, parent, child, release) = held_child().await;
    let runtime = app.get_runtime(&parent).await.unwrap();
    let mut context = app.top_level_spawn_context(&parent).await.unwrap();
    context.remaining_depth = 0;
    let tools = app.session_tools(&context, &runtime.host, true, &app.tools());
    assert!(tools.get("spawn").is_none());
    let tool = tools.get("agent_transcript").unwrap();
    let mut ctx = rb_tools::ToolContext::new(scratch_dir());
    ctx.session_id = parent;
    ctx.state.insert(context);
    let read = tool.run(serde_json::json!({"spawn_id":child}), &ctx);
    let page = tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .expect("inspect without waiting for completion");
    assert!(!page.is_error, "{}", page.text);
    let result: serde_json::Value = serde_json::from_str(&page.text).unwrap();
    assert_eq!(result["running"], true);
    assert_eq!(result["messages"][0]["content"][0]["text"], "look");
    release.notify_one();
    run_ended(&app, &child).await;
}

/// A queued message waits for the running turn to end and starts the next
/// turn of the same run: the parent hears one end, after both turns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_message_runs_as_the_childs_next_turn_in_the_same_run() {
    let (app, _parent, child, release) = held_child().await;
    assert!(
        app.turn_running(&child),
        "a running child holds its turn slot"
    );
    let admitted = app
        .submit_input(&child, "tui", message("then this", Delivery::Queue, "q-1"))
        .await
        .expect("admitted");
    assert!(
        matches!(
            admitted,
            ServerEvent::InputAdmitted {
                outcome: Admission::Pending,
                ..
            }
        ),
        "{admitted:?}"
    );
    release.notify_one();
    run_ended(&app, &child).await;
    let record = app.store().load(&child).await.unwrap();
    let texts = transcript_texts(&record);
    let look = texts.iter().position(|t| t == "look").expect("the task");
    let then = texts
        .iter()
        .position(|t| t == "then this")
        .expect("the queued message");
    assert!(look < then, "{texts:?}");
    assert_eq!(texts.last().map(String::as_str), Some("ack"), "{texts:?}");
    assert!(!app.turn_running(&child));
    assert!(app.queued_inputs(&child).is_empty());
}

/// A steer joins the running turn of the child, as it joins any session's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_joins_the_running_turn_of_the_child() {
    let (app, _parent, child, release) = held_child().await;
    let bus = app.get_bus(&child).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    bus.observe(tx);
    let _initial = rx.try_recv().unwrap();
    app.submit_input(&child, "tui", message("steer this", Delivery::Steer, "s-1"))
        .await
        .unwrap();
    let waiting = |event: &ServerEvent| {
        matches!(event, ServerEvent::InputQueue { session_id, items }
        if session_id == &child && items.len() == 1 && items[0].text == "steer this"
            && items[0].delivery == Delivery::Steer)
    };
    assert!(
        rx.try_recv()
            .unwrap()
            .to_server_events()
            .iter()
            .any(waiting)
    );
    // A user who leaves and reopens the child while the request is in
    // flight sees the same pending message in the new watch.
    let (tx, mut reopened) = tokio::sync::mpsc::unbounded_channel();
    bus.observe(tx);
    assert!(
        reopened
            .try_recv()
            .unwrap()
            .to_server_events()
            .iter()
            .any(waiting)
    );
    release.notify_one();
    run_ended(&app, &child).await;
    let mut events = Vec::new();
    while let Ok(frame) = reopened.try_recv() {
        events.extend(frame.to_server_events());
    }
    assert!(events.iter().any(|e| matches!(e,
        ServerEvent::InputDelivered { client_msg_id, .. } if client_msg_id == "s-1")));
    assert!(events.iter().any(|e| matches!(e,
        ServerEvent::InputQueue { items, .. } if items.is_empty())));
    assert_eq!(events.iter().filter(|e| matches!(e, ServerEvent::MessageAdded { message }
        if matches!(message.content.first(), Some(ContentBlock::Text {text}) if text == "steer this"))).count(), 1);
    let record = app.store().load(&child).await.unwrap();
    let texts = transcript_texts(&record);
    assert!(texts.iter().any(|t| t == "steer this"), "{texts:?}");
    assert!(app.queued_inputs(&child).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_steer_at_the_limit_survives_for_the_next_run_without_granting_more_turns() {
    let (app, _, child, release) = held_child_with_limit(Some(1)).await;
    app.submit_input(
        &child,
        "tui",
        message("check the parser", Delivery::Steer, "s-2"),
    )
    .await
    .unwrap();
    release.notify_one();
    run_ended(&app, &child).await;
    let outcome = app.spawns.view(&child).unwrap().outcome.unwrap();
    assert!(
        outcome.is_error() && outcome.output.contains("max_turns reached (1)"),
        "{outcome:?}"
    );
    assert!(outcome.output.contains("pending message"));
    let record = app.store().load(&child).await.unwrap();
    assert_eq!(
        transcript_texts(&record).last().unwrap(),
        "check the parser"
    );
    assert!(app.queued_inputs(&child).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sending_now_replaces_a_blocked_turn_without_ending_the_child_run() {
    let (app, _parent, child, _release) = held_child().await;
    let generation = app.spawns.generation(&child);
    app.submit_input(
        &child,
        "tui",
        message("answer now", Delivery::Interrupt, "now-1"),
    )
    .await
    .unwrap();
    // No release. Only cancelling the pending request can let this message run.
    until_child_texts(&app, &child, &["answer now", "ack"]).await;
    run_ended(&app, &child).await;
    assert_eq!(app.spawns.generation(&child), generation);
    assert!(!app.spawns.view(&child).unwrap().outcome.unwrap().is_error());
}

/// An interrupt of the child's turn (the slot's token, as `CancelTurn`
/// raises it) ends its run as cancelled, never as an owner stop, and a
/// message then runs the finished child again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_ends_the_run_without_an_owner_stop_and_a_message_runs_it_again() {
    let (app, parent, child, release) = held_child().await;
    let generation = app.spawns.generation(&child);
    app.cancel_turn(&child).await.expect("the child's slot");
    release.notify_one();
    run_ended(&app, &child).await;
    until_forgotten(&app, &child).await;
    assert!(
        !app.owner_stopped(&child).await,
        "an interrupt stops nothing for good"
    );
    assert!(
        app.spawns
            .roster_of(&parent)
            .iter()
            .any(|run| run.run_id == child && run.status == rb_ipc::AgentRunStatus::Cancelled),
        "the user sees that the child has stopped"
    );
    assert_eq!(
        app.spawns.roster_of(&parent)[0].activity.as_deref(),
        Some("paused")
    );
    assert!(!app.spawns.report_pending(&child, generation));
    assert!(!app.inject_queue(&parent).has_wake_note(|_| true));

    let admitted = app
        .submit_input(&child, "tui", message("go on", Delivery::Steer, "r-1"))
        .await
        .expect("a finished child runs again");
    assert!(
        matches!(
            admitted,
            ServerEvent::InputAdmitted {
                outcome: Admission::Started,
                ..
            }
        ),
        "{admitted:?}"
    );
    until_child_texts(&app, &child, &["go on", "ack"]).await;
}

/// A note that asks to wake a child (a job or a message ended) never starts
/// a lead turn on it, even in the moment its run has let go of the slot and
/// its session is still live: the child's run takes its own notes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wake_note_for_a_child_starts_no_lead_turn() {
    let (app, _parent, child, release) = held_child().await;
    let token = app.free_turn_for_test(&child).expect("slot");
    app.clone()
        .queue_core_note(
            child.clone(),
            rb_schema::hook::NoteSpec::new("job.1", "Job 1 exited 0."),
            true,
            None,
        )
        .await;
    assert_eq!(
        app.schedule_now(&child).await,
        crate::turns::Started::Nothing
    );
    assert!(!app.turn_running(&child), "no turn took the child's slot");
    assert!(
        app.inject_queue(&child).wants_wake(),
        "the note still waits"
    );
    app.hold_turn_for_test(&child, token);
    release.notify_one();
    run_ended(&app, &child).await;
}

/// A child whose run ended keeps nothing of its inbox: no input queue, no
/// notes, no news epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ended_child_keeps_no_inbox() {
    let (app, _parent, child, release) = held_child().await;
    app.inject_queue(&child).push(
        rb_schema::hook::Note::core(rb_schema::hook::NoteSpec::new("later", "for later")),
        false,
    );
    let _news = app.inbox.subscribe(&child);
    assert!(app.inbox_kept(&child));
    release.notify_one();
    run_ended(&app, &child).await;
    until("the child's inbox goes", || !app.inbox_kept(&child)).await;
}

/// A message that comes as the child's run frees its slot is refused, not
/// left in a queue no turn will take: no plain turn ever starts for a child.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_plain_turn_starts_for_a_child_without_its_run() {
    let (app, _parent, child, release) = held_child().await;
    // The run's slot goes, as it does when the run decides to end.
    let token = app.free_turn_for_test(&child).expect("slot");
    let error = app
        .submit_input(&child, "tui", message("late", Delivery::Steer, "l-1"))
        .await
        .expect_err("no turn would take it");
    assert!(
        error.to_string().contains("run has just ended"),
        "{error:#}"
    );
    assert!(app.queued_inputs(&child).is_empty());
    assert_eq!(
        app.schedule_now(&child).await,
        crate::turns::Started::Nothing
    );
    app.hold_turn_for_test(&child.clone(), token);
    release.notify_one();
    run_ended(&app, &child).await;
}
