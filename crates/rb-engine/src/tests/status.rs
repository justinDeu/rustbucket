//! The status snapshot a session's clients get: on open, after each response,
//! and when a setting changes.

use super::*;
use rb_ipc::ServerMessage;
use rb_ipc::stream::{Event, SessionEvent};
use rb_providers::testing::{ScriptedProvider, stop, text};
use rb_schema::status::StatusSnapshot;
use rb_schema::usage::{ModelPricing, SubscriptionUsage, SubscriptionWindow, Usage};
use tokio::sync::mpsc::UnboundedReceiver;

struct Opened {
    app: Arc<Engine>,
    id: String,
    /// The status in the reply to the open, and the event just after it.
    opened: StatusSnapshot,
    rx: UnboundedReceiver<Arc<ServerMessage>>,
}

async fn open(provider: &str, model: &str) -> Opened {
    let config = fake_config();
    let cwd = config.paths.data_dir.to_string_lossy().to_string();
    let app = Arc::new(build_engine(config).expect("build_engine"));
    let events = app
        .open_session(None, provider.into(), model.into(), cwd)
        .await
        .expect("open_session");
    let id = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened");
    assert!(matches!(events[0], ServerEvent::SessionOpened { .. }));
    let ServerEvent::StatusChanged { status } = events[1].clone() else {
        panic!("the status follows the open: {:?}", events[1]);
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.attach_writer(&id, tx).await.expect("attach_writer");
    Opened {
        app,
        id,
        opened: status,
        rx,
    }
}

/// Answer one user message with `usage` from a scripted provider.
async fn respond(open: &Opened, usage: Usage) {
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(Some(usage))]]);
    let (name, model) = open.app.session_selection(&open.id).await;
    open.app
        .providers
        .select(
            &open.id,
            ProviderSlot {
                provider,
                name,
                model,
            },
        )
        .await;
    let runner = TurnRunner::new(open.app.clone());
    let cancel = runner.claim(&open.id).await.expect("a free turn slot");
    let bus = open.app.get_bus(&open.id).await.expect("bus");
    runner
        .run(
            open.id.clone(),
            bus,
            cancel,
            TurnWork::Message(vec![ContentBlock::Text { text: "hi".into() }]),
        )
        .await;
}

fn stream(rx: &mut UnboundedReceiver<Arc<ServerMessage>>) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    while let Ok(message) = rx.try_recv() {
        if let ServerMessage::Event(event) = message.as_ref() {
            out.push(event.clone());
        }
    }
    out
}

/// The statuses of a stream, in order.
fn statuses(events: &[SessionEvent]) -> Vec<StatusSnapshot> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Status { status } => Some(status.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_anthropic_session_reports_its_context_cost_and_cache_split() {
    let mut s = open("anthropic", "claude-sonnet-4-5").await;
    let price = s
        .app
        .model_catalog()
        .pricing("anthropic", "claude-sonnet-4-5");
    assert!(matches!(price, ModelPricing::PerToken { .. }));
    let window = s
        .app
        .model_catalog()
        .context_window("anthropic", "claude-sonnet-4-5")
        .expect("the catalog knows the window");

    assert_eq!(s.opened.provider, "anthropic");
    assert_eq!(s.opened.model, "claude-sonnet-4-5");
    assert_eq!(s.opened.mode, "regular");
    assert_eq!(s.opened.context.window, Some(window));
    assert_eq!(s.opened.context.percent, Some(0));
    assert_eq!(s.opened.session_cost, Some(0.0));
    assert_eq!(s.opened.last_usage, None);
    assert!(s.opened.cwd.is_some());

    let usage = Usage {
        input_tokens: 80_000,
        output_tokens: 400,
        cache_creation_tokens: Some(3_000),
        cache_read_tokens: Some(70_000),
        ..Usage::default()
    };
    respond(&s, usage.clone()).await;

    let events = stream(&mut s.rx);
    let status = statuses(&events)
        .pop()
        .expect("a status after the response");
    assert_eq!(status.context.used, 80_400);
    assert_eq!(
        status.context.percent,
        Some(((80_400.0 / f64::from(window) * 100.0) + 0.5).floor() as u32)
    );
    assert_eq!(status.session_cost, price.cost(&usage));
    assert!(status.session_cost.unwrap() > 0.0);
    let split = status.last_usage.expect("the last response");
    assert_eq!(
        (
            split.input,
            split.cache_read,
            split.cache_write,
            split.output
        ),
        (7_000, 70_000, 3_000, 400)
    );

    // The status follows the usage in the stream, and the record keeps the
    // model's own total.
    let usage_at = events
        .iter()
        .position(|e| matches!(e.event, Event::Usage { .. }))
        .expect("usage");
    assert!(matches!(events[usage_at + 1].event, Event::Status { .. }));
    let session = s.app.get_session(&s.id).await.expect("session");
    let record = session.lock().await;
    assert_eq!(record.model_usage.len(), 1);
    assert_eq!(record.model_usage[0].provider, "anthropic");
    assert_eq!(record.model_usage[0].model, "claude-sonnet-4-5");
    assert_eq!(record.model_usage[0].usage, usage);
    assert_eq!(record.model_usage[0].cost_usd, price.cost(&usage));
}

#[tokio::test]
async fn a_codex_subscription_session_has_no_cost_and_shows_its_windows() {
    let mut s = open("openai-chatgpt", "gpt-5.4").await;
    assert_eq!(
        s.app.model_catalog().pricing("openai-chatgpt", "gpt-5.4"),
        ModelPricing::Subscription
    );
    assert_eq!(s.opened.session_cost, Some(0.0));
    assert_eq!(s.opened.rate_limits, None);

    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let windows = SubscriptionUsage {
        five_hour: Some(SubscriptionWindow {
            percent_left: Some(62.0),
            reset_at_ms: Some(1_759_518_000_000),
            limit_window_seconds: Some(18_000),
        }),
        weekly: Some(SubscriptionWindow {
            percent_left: Some(80.0),
            reset_at_ms: None,
            limit_window_seconds: Some(604_800),
        }),
    };
    bus.send(ServerEvent::SubscriptionUsageUpdated {
        usage: windows.clone(),
        provider: Some("openai-chatgpt".into()),
    });
    respond(
        &s,
        Usage {
            input_tokens: 20_000,
            output_tokens: 100,
            ..Usage::default()
        },
    )
    .await;

    let status = statuses(&stream(&mut s.rx)).pop().expect("a status");
    assert_eq!(status.session_cost, Some(0.0));
    assert_eq!(status.rate_limits, Some(windows));
    assert_eq!(status.context.used, 20_100);
    assert!(status.context.percent.is_some());
    let session = s.app.get_session(&s.id).await.expect("session");
    assert_eq!(session.lock().await.model_usage[0].cost_usd, Some(0.0));
}

#[tokio::test]
async fn a_model_the_catalog_does_not_know_has_no_percent_and_no_cost() {
    let mut s = open("anthropic", "model-nobody-has-heard-of").await;
    assert_eq!(s.opened.context.window, None);
    assert_eq!(s.opened.context.percent, None);
    respond(
        &s,
        Usage {
            input_tokens: 5_000,
            output_tokens: 50,
            ..Usage::default()
        },
    )
    .await;
    let status = statuses(&stream(&mut s.rx)).pop().expect("a status");
    assert_eq!(status.context.used, 5_050);
    assert_eq!(status.context.percent, None);
    assert_eq!(status.session_cost, None);
}

#[tokio::test]
async fn a_changed_mode_effort_or_model_sends_a_status() {
    let mut s = open("anthropic", "claude-sonnet-4-5").await;
    s.app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .expect("set_permission_mode");
    s.app
        .set_reasoning_effort(&s.id, ReasoningEffort::High)
        .await
        .expect("set_reasoning_effort");
    s.app
        .set_model(&s.id, "claude-haiku-4-5-20251001".into())
        .await
        .expect("set_model");

    let got = statuses(&stream(&mut s.rx));
    let [mode, effort, model] = got.as_slice() else {
        panic!("one status per change: {got:?}");
    };
    assert_eq!(mode.mode, "plan");
    assert_eq!(effort.effort, Some(ReasoningEffort::High));
    assert_eq!(effort.mode, "plan");
    assert_eq!(model.model, "claude-haiku-4-5-20251001");
    assert_eq!(model.effort, Some(ReasoningEffort::High));
    assert_eq!(
        model.context.window,
        s.app
            .model_catalog()
            .context_window("anthropic", "claude-haiku-4-5-20251001")
    );

    // The same mode again changes nothing.
    s.app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .expect("set_permission_mode");
    assert!(statuses(&stream(&mut s.rx)).is_empty());
}

#[tokio::test]
async fn a_model_switch_keeps_one_total_per_model_and_one_session_cost() {
    let s = open("anthropic", "claude-sonnet-4-5").await;
    let usage = Usage {
        input_tokens: 10_000,
        output_tokens: 10_000,
        ..Usage::default()
    };
    respond(&s, usage.clone()).await;
    s.app
        .set_model(&s.id, "claude-haiku-4-5-20251001".into())
        .await
        .expect("set_model");
    respond(&s, usage.clone()).await;
    respond(&s, usage.clone()).await;

    let lead = s
        .app
        .model_catalog()
        .pricing("anthropic", "claude-sonnet-4-5");
    let other = s
        .app
        .model_catalog()
        .pricing("anthropic", "claude-haiku-4-5-20251001");
    let session = s.app.get_session(&s.id).await.expect("session");
    let record = session.lock().await;
    let [first, second] = record.model_usage.as_slice() else {
        panic!("{:?}", record.model_usage);
    };
    assert_eq!(first.model, "claude-sonnet-4-5");
    assert_eq!(first.usage.input_tokens, 10_000);
    assert_eq!(first.cost_usd, lead.cost(&usage));
    assert_eq!(second.model, "claude-haiku-4-5-20251001");
    assert_eq!(second.usage.input_tokens, 20_000);
    let two = other.cost(&usage).unwrap() * 2.0;
    assert!((second.cost_usd.unwrap() - two).abs() < 1e-9);
    let total = lead.cost(&usage).unwrap() + two;
    assert!((record.cost_usd.unwrap() - total).abs() < 1e-9);
}

#[tokio::test]
async fn a_client_that_attaches_later_starts_from_the_current_status() {
    let s = open("anthropic", "claude-sonnet-4-5").await;
    respond(
        &s,
        Usage {
            input_tokens: 40_000,
            output_tokens: 10,
            ..Usage::default()
        },
    )
    .await;
    let now = s.app.status_snapshot(&s.id).await.expect("a status");
    assert_eq!(now.context.used, 40_010);
    assert!(s.app.status_snapshot("no-such-session").await.is_none());
}

#[tokio::test]
async fn a_response_reports_where_the_requests_tokens_went() {
    let mut s = open("anthropic", "claude-sonnet-4-5").await;
    assert_eq!(
        s.opened.breakdown, None,
        "nothing assembled before a request"
    );

    respond(
        &s,
        Usage {
            input_tokens: 80_000,
            output_tokens: 400,
            cache_read_tokens: Some(70_000),
            ..Usage::default()
        },
    )
    .await;
    let status = statuses(&stream(&mut s.rx))
        .pop()
        .expect("a status after the response");
    let breakdown = status.breakdown.expect("the request's shape");
    assert!(breakdown.system > 0, "the assembled prompt");
    assert!(breakdown.tools > 0, "the schemas of the tools offered");
    assert!(breakdown.messages > 0, "the messages sent");
    assert_eq!(breakdown.attachments, 0, "no pictures in the request");

    // The record holds what it was last assembled as, so a reopen shows it.
    let session = s.app.get_session(&s.id).await.expect("session");
    assert_eq!(session.lock().await.context_breakdown, Some(breakdown));
}

#[tokio::test]
async fn a_cost_report_lists_each_response_and_the_models_own_totals() {
    let mut s = open("anthropic", "claude-sonnet-4-5").await;
    let price = s
        .app
        .model_catalog()
        .pricing("anthropic", "claude-sonnet-4-5");
    let usage = Usage {
        input_tokens: 1_000,
        output_tokens: 50,
        ..Usage::default()
    };
    respond(&s, usage.clone()).await;
    respond(&s, usage.clone()).await;
    let _drained = stream(&mut s.rx);

    // A turn holding the session must not hold the report up: it reads the
    // log, as the turn list does.
    let held = s.app.get_session(&s.id).await.expect("session");
    let _turn_holds_it = held.lock().await;
    let events = tokio::time::timeout(std::time::Duration::from_secs(2), s.app.cost_report(&s.id))
        .await
        .expect("the report must not wait for the session lock")
        .expect("cost_report");
    let ServerEvent::CostReport {
        turns,
        models,
        session_cost,
        ..
    } = &events[0]
    else {
        panic!("expected CostReport, got {:?}", events[0]);
    };
    assert_eq!(turns.len(), 2, "one row per response booked");
    for row in turns {
        assert_eq!(row.provider, "anthropic");
        assert_eq!(row.model, "claude-sonnet-4-5");
        assert_eq!(row.usage, usage);
        assert_eq!(row.cost_usd, price.cost(&usage));
        assert!(row.at_ms > 0);
    }
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].usage, {
        let mut twice = usage.clone();
        twice.add(&usage);
        twice
    });
    let cost = price.cost(&usage).unwrap();
    assert_eq!(session_cost, &Some(2.0 * cost));
}
