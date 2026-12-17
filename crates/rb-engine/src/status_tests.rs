use super::*;
use crate::bus::SessionBus;
use rb_ipc::stream::{Event, SessionEvent};
use rb_ipc::{JobInfo, JobStatus, ServerMessage};
use rb_schema::usage::{SubscriptionWindow, Usage};
use std::sync::Arc;
use tokio::sync::mpsc;

fn seeded(provider: &str, model: &str, window: Option<u32>) -> StatusTracker {
    let mut tracker = StatusTracker::default();
    tracker.seed(StatusSnapshot {
        provider: provider.into(),
        model: model.into(),
        effort: Some(ReasoningEffort::Medium),
        mode: "regular".into(),
        cwd: Some("/work".into()),
        context: ContextStatus::of(0, window),
        session_cost: Some(0.0),
        ..StatusSnapshot::default()
    });
    tracker
}

/// A response of an Anthropic model: the prompt is mostly read from the
/// cache, some was written to it.
fn anthropic_response() -> Usage {
    Usage {
        input_tokens: 84_000,
        output_tokens: 120,
        cache_creation_tokens: Some(4_000),
        cache_read_tokens: Some(79_900),
        ..Usage::default()
    }
}

fn usage_event(turn: Usage, context: u32, cost: Option<f64>) -> ServerEvent {
    ServerEvent::UsageUpdated {
        session_total: turn.clone(),
        turn,
        last_context_tokens: context,
        session_cost: cost,
        breakdown: None,
        spend: None,
    }
}

fn job(id: &str, status: JobStatus) -> JobInfo {
    JobInfo {
        id: id.into(),
        command: "sleep 9".into(),
        status,
        exit_code: None,
        signal: None,
        started_at: 1,
        finished_at: None,
        log_path: "/tmp/j.log".into(),
        log_bytes: 0,
        cwd: None,
    }
}

#[test]
fn a_session_with_cache_tokens_fills_the_window_by_its_whole_prompt() {
    let mut tracker = seeded("anthropic", "claude-sonnet-5", Some(200_000));
    // 84 000 prompt tokens, cached or not, and 120 reply tokens.
    tracker.observe(&usage_event(anthropic_response(), 84_120, Some(0.84)));
    let status = tracker.current();
    assert_eq!(status.context.used, 84_120);
    assert_eq!(status.context.window, Some(200_000));
    assert_eq!(status.context.percent, Some(42));
    assert_eq!(status.session_cost, Some(0.84));
    let split = status.last_usage.expect("the last response");
    assert_eq!(
        (
            split.input,
            split.cache_read,
            split.cache_write,
            split.output
        ),
        (100, 79_900, 4_000, 120)
    );
}

#[test]
fn switching_provider_clears_account_limits() {
    let mut tracker = seeded("openai-chatgpt", "gpt", None);
    tracker.observe(&ServerEvent::SubscriptionUsageUpdated {
        usage: SubscriptionUsage {
            five_hour: Some(SubscriptionWindow {
                percent_left: Some(0.0),
                ..Default::default()
            }),
            ..Default::default()
        },
        provider: Some("openai-chatgpt".into()),
    });
    tracker.set_selection("anthropic", "claude", None);
    assert_eq!(tracker.current().rate_limits, None);
    tracker.observe(&ServerEvent::SubscriptionUsageUpdated {
        usage: SubscriptionUsage {
            five_hour: Some(SubscriptionWindow {
                percent_left: Some(70.0),
                ..Default::default()
            }),
            ..Default::default()
        },
        provider: Some("openai-chatgpt".into()),
    });
    assert_eq!(tracker.current().rate_limits, None);
}

#[test]
fn a_provider_without_windows_has_none() {
    let mut tracker = seeded("p", "m", Some(1000));
    tracker.observe(&ServerEvent::SubscriptionUsageUpdated {
        usage: SubscriptionUsage::default(),
        provider: Some("p".into()),
    });
    assert_eq!(tracker.current().rate_limits, None);
}

#[test]
fn a_model_without_a_known_window_has_no_percent() {
    let mut tracker = seeded("local", "tiny", None);
    tracker.observe(&usage_event(anthropic_response(), 84_120, None));
    let status = tracker.current();
    assert_eq!(status.context.used, 84_120);
    assert_eq!(status.context.percent, None);
    assert_eq!(status.session_cost, None);
}

#[test]
fn a_model_switch_measures_the_same_context_against_the_new_window() {
    let mut tracker = seeded("p", "small", Some(100_000));
    tracker.observe(&usage_event(anthropic_response(), 50_000, Some(1.0)));
    assert_eq!(tracker.current().context.percent, Some(50));
    tracker.set_selection("p", "big", Some(1_000_000));
    let status = tracker.current();
    assert_eq!(status.model, "big");
    assert_eq!(status.context.percent, Some(5));
    tracker.set_selection("p", "unknown", None);
    assert_eq!(tracker.current().context.percent, None);
}

#[test]
fn a_response_without_usage_keeps_the_last_split() {
    let mut tracker = seeded("p", "m", Some(1000));
    tracker.observe(&usage_event(anthropic_response(), 500, Some(1.0)));
    tracker.observe(&usage_event(Usage::default(), 500, Some(1.0)));
    assert_eq!(tracker.current().last_usage.unwrap().cache_read, 79_900);
}

#[test]
fn a_compactions_request_is_not_the_last_response() {
    let mut tracker = seeded("p", "m", Some(100_000));
    let mut response = usage_event(anthropic_response(), 90_000, Some(1.0));
    if let ServerEvent::UsageUpdated { breakdown, .. } = &mut response {
        *breakdown = Some(rb_schema::status::ContextBreakdown {
            messages: 90_000,
            ..Default::default()
        });
    }
    tracker.observe(&response);
    let before = tracker.current().last_usage;
    assert!(tracker.current().breakdown.is_some());
    let summary = Usage {
        input_tokens: 90_000,
        output_tokens: 2_000,
        ..Usage::default()
    };
    tracker.observe(&ServerEvent::CompactionFinished {
        trigger: rb_schema::transcript::CompactionTrigger::Manual,
        message: rb_schema::transcript::TranscriptMessage::system_text("summary"),
        last_context_tokens: 8_000,
    });
    assert_eq!(tracker.current().breakdown, None);
    tracker.observe(&usage_event(summary, 8_000, Some(1.2)));
    let status = tracker.current();
    assert_eq!(status.last_usage, before);
    assert_eq!(status.context.percent, Some(8));
    assert_eq!(status.session_cost, Some(1.2));

    // The next response is a response again.
    tracker.observe(&usage_event(anthropic_response(), 20_000, Some(1.3)));
    assert_eq!(tracker.current().last_usage.unwrap().output, 120);
}

#[test]
fn running_jobs_and_agents_are_counted_and_leave_when_they_end() {
    let mut tracker = seeded("p", "m", None);
    let started = |id: &str| ServerEvent::JobUpdated {
        session_id: "s".into(),
        job: job(id, JobStatus::Running),
    };
    let ended = |id: &str| ServerEvent::JobUpdated {
        session_id: "s".into(),
        job: job(id, JobStatus::Exited),
    };
    tracker.observe(&started("j1"));
    tracker.observe(&started("j2"));
    // A job that reports twice counts once.
    tracker.observe(&started("j2"));
    assert_eq!(tracker.current().running_jobs, 2);
    tracker.observe(&ended("j1"));
    assert_eq!(tracker.current().running_jobs, 1);

    tracker.observe(&ServerEvent::ChildSpawned {
        parent_session_id: "s".into(),
        child_session_id: "c1".into(),
        agent: "explore".into(),
        focus: None,
        parent_tool_use_id: None,
        surface: Default::default(),
    });
    assert_eq!(tracker.current().running_agents, 1);
    tracker.observe(&ServerEvent::ChildFinished {
        parent_session_id: "s".into(),
        child_session_id: "c1".into(),
        agent: "explore".into(),
        focus: None,
        is_error: false,
        status: None,
    });
    assert_eq!(tracker.current().running_agents, 0);
}

#[test]
fn a_rewind_brings_back_the_settings_of_the_turns_that_stay() {
    let mut tracker = seeded("a", "one", Some(100_000));
    tracker.observe(&usage_event(anthropic_response(), 90_000, Some(2.0)));
    tracker.observe(&ServerEvent::SessionRewound {
        earlier: 0,
        session_id: "s".into(),
        revision: 1,
        removed_messages: 4,
        messages: Vec::new(),
        permission_mode: "plan".into(),
        mode_stamp: None,
        usage_total: Usage::default(),
        last_context_tokens: 10_000,
        session_cost: Some(2.0),
        provider: "b".into(),
        model: "two".into(),
        reasoning_effort: None,
        context_window: Some(50_000),
        code: None,
        notice: None,
    });
    let status = tracker.current();
    assert_eq!(
        (status.provider.as_str(), status.model.as_str()),
        ("b", "two")
    );
    assert_eq!(status.mode, "plan");
    assert_eq!(status.effort, None);
    assert_eq!(status.context.percent, Some(20));
    assert_eq!(status.last_usage, None);
}

#[test]
fn a_tracker_nobody_seeded_publishes_nothing() {
    let mut tracker = StatusTracker::default();
    tracker.observe(&usage_event(anthropic_response(), 500, Some(1.0)));
    tracker.set_mode("plan");
    assert_eq!(tracker.take_change(), None);
}

#[test]
fn only_a_difference_is_taken() {
    let mut tracker = seeded("p", "m", Some(1000));
    assert_eq!(tracker.take_change(), None, "the seed is already known");
    tracker.set_mode("plan");
    assert_eq!(tracker.take_change().map(|s| s.mode), Some("plan".into()));
    assert_eq!(tracker.take_change(), None);
    tracker.set_mode("plan");
    assert_eq!(tracker.take_change(), None, "the same mode again");
    tracker.set_queued_inputs(2);
    assert_eq!(tracker.take_change().map(|s| s.queued_inputs), Some(2));
}

#[test]
fn a_second_seed_leaves_the_figures_alone() {
    let mut tracker = seeded("p", "m", Some(1000));
    tracker.observe(&usage_event(anthropic_response(), 500, Some(1.0)));
    tracker.seed(StatusSnapshot::default());
    assert_eq!(tracker.current().context.used, 500);
}

// --- on the bus ---------------------------------------------------------

fn events(rx: &mut mpsc::UnboundedReceiver<Arc<ServerMessage>>) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    while let Ok(message) = rx.try_recv() {
        if let ServerMessage::Event(event) = message.as_ref() {
            out.push(event.clone());
        }
    }
    out
}

fn kinds(events: &[SessionEvent]) -> Vec<&'static str> {
    events
        .iter()
        .map(|e| match &e.event {
            Event::Usage { .. } => "usage",
            Event::Status { .. } => "status",
            Event::RateLimit { .. } => "rate_limit",
            Event::Notice { .. } => "notice",
            _ => "other",
        })
        .collect()
}

fn seeded_bus() -> (SessionBus, mpsc::UnboundedReceiver<Arc<ServerMessage>>) {
    let bus = SessionBus::new("s1");
    bus.seed_status(StatusSnapshot {
        provider: "anthropic".into(),
        model: "claude-sonnet-5".into(),
        mode: "regular".into(),
        context: ContextStatus::of(0, Some(200_000)),
        session_cost: Some(0.0),
        ..StatusSnapshot::default()
    });
    let (tx, rx) = mpsc::unbounded_channel();
    bus.attach(tx);
    (bus, rx)
}

#[test]
fn a_status_follows_the_usage_that_changed_it() {
    let (bus, mut rx) = seeded_bus();
    bus.send_in_turn(usage_event(anthropic_response(), 84_120, Some(0.84)), "t1");
    let got = events(&mut rx);
    assert_eq!(kinds(&got), ["usage", "status"]);
    assert_eq!(got[1].seq, got[0].seq + 1);
    assert_eq!(got[1].turn_id.as_deref(), Some("t1"));
    let Event::Status { status } = &got[1].event else {
        unreachable!()
    };
    assert_eq!(status.context.percent, Some(42));
    assert_eq!(status.session_cost, Some(0.84));
}

#[test]
fn an_outputs_cleared_marker_publishes_the_smaller_context_without_old_attribution() {
    use rb_schema::transcript::{Role, TranscriptMessage};

    let (bus, mut rx) = seeded_bus();
    let mut response = usage_event(anthropic_response(), 84_120, Some(0.84));
    if let ServerEvent::UsageUpdated { breakdown, .. } = &mut response {
        *breakdown = Some(rb_schema::status::ContextBreakdown {
            messages: 84_000,
            ..Default::default()
        });
    }
    bus.send_in_turn(response, "t1");
    let before = bus.status().unwrap();
    assert!(before.breakdown.is_some());
    events(&mut rx);

    bus.send_in_turn(
        ServerEvent::MessageAdded {
            message: TranscriptMessage::new(
                Role::System,
                vec![ContentBlock::OutputsCleared {
                    tool_use_ids: vec!["old".into()],
                    cleared_at: 1,
                    tokens_before: 84_120,
                    tokens_after: 20_000,
                }],
            ),
        },
        "t2",
    );
    let got = events(&mut rx);
    let [marker, update] = got.as_slice() else {
        panic!("expected the marker and its status update: {got:?}");
    };
    assert!(matches!(marker.event, Event::SystemMessage { .. }));
    let Event::Status { status } = &update.event else {
        panic!("expected a status update: {update:?}");
    };
    assert_eq!(status.context, ContextStatus::of(20_000, Some(200_000)));
    assert_eq!(status.breakdown, None);
    assert_eq!(status.session_cost, before.session_cost);
    assert_eq!(status.last_usage, before.last_usage);
}

#[test]
fn an_event_that_changes_nothing_sends_no_status() {
    let (bus, mut rx) = seeded_bus();
    bus.send(usage_event(anthropic_response(), 84_120, Some(0.84)));
    events(&mut rx);
    bus.send(usage_event(anthropic_response(), 84_120, Some(0.84)));
    assert_eq!(kinds(&events(&mut rx)), ["usage"]);
}

#[test]
fn a_bus_with_no_session_opened_on_it_sends_no_status() {
    let bus = SessionBus::for_child("c", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    bus.attach(tx);
    bus.send(usage_event(anthropic_response(), 84_120, Some(0.84)));
    assert_eq!(kinds(&events(&mut rx)), ["usage"]);
    assert_eq!(bus.status(), None);
}

#[test]
fn a_setting_changed_beside_the_events_is_sent_on_its_own() {
    let (bus, mut rx) = seeded_bus();
    bus.update_status(|status| status.set_mode("plan"));
    let got = events(&mut rx);
    assert_eq!(kinds(&got), ["status"]);
    let Event::Status { status } = &got[0].event else {
        unreachable!()
    };
    assert_eq!(status.mode, "plan");
    bus.update_status(|status| status.set_mode("plan"));
    assert!(events(&mut rx).is_empty());
}

#[test]
fn a_job_that_starts_shows_in_the_count_without_entering_the_stream_twice() {
    let (bus, mut rx) = seeded_bus();
    bus.send(ServerEvent::JobUpdated {
        session_id: "s1".into(),
        job: job("j1", JobStatus::Running),
    });
    // The job update itself is a push, the status is the stream event.
    assert_eq!(kinds(&events(&mut rx)), ["status"]);
    assert_eq!(bus.status().unwrap().running_jobs, 1);
}

/// A client that lost its connection resumes after the last `seq` it saw and
/// gets the status events it missed, in order, once each.
#[test]
fn a_resuming_client_gets_the_statuses_it_missed() {
    let (bus, mut rx) = seeded_bus();
    bus.send(usage_event(anthropic_response(), 20_000, Some(0.1)));
    let seen = events(&mut rx).last().unwrap().seq;
    bus.send(usage_event(anthropic_response(), 40_000, Some(0.2)));
    bus.update_status(|status| status.set_mode("plan"));
    let (tx, mut resumed) = mpsc::unbounded_channel();
    let (_, replayed) = bus.attach_after(tx, Some(seen));
    assert!(replayed);
    let got = events(&mut resumed);
    assert_eq!(kinds(&got), ["usage", "status", "status"]);
    assert!(got.windows(2).all(|pair| pair[1].seq == pair[0].seq + 1));
    assert_eq!(got[0].seq, seen + 1);
}
