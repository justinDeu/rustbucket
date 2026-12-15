//! Tests for how the turn loop treats what the provider layer hands it:
//! output limits, usage accounting, retries, and failed streams.
//!
//! They drive `run_turn_with_options` with a scripted provider and the real
//! session store and permission engine, and assert on the transcript, the
//! persisted session, and the events a client would see.

use crate::agents::{AgentDefinition, AgentModelDefaults, AgentPrompt, ToolCapability};
use crate::session::SessionRecord;
use crate::session::store::SessionStore;
use crate::turn::{RunTurnOptions, TurnInput, TurnOutcome, TurnSetup, run_turn_with_options};
use anyhow::Result;
use rb_providers::testing::{ScriptedProvider, stop, text, tool_call};
use rb_providers::{
    OutputLimit, Provider, ProviderError, ProviderErrorKind, ProviderEvent, RetryPolicy,
    RetryingProvider, Usage,
};
use rb_schema::event::{RetryCause, TurnEvent};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use rb_testing::TestDir;
use rb_tools::permissions::PermissionEngine;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// A session with one user message, plus everything a turn needs.
struct Harness {
    session: Arc<Mutex<SessionRecord>>,
    store: Arc<SessionStore>,
    engine: Arc<PermissionEngine>,
    dir: TestDir,
}

impl Harness {
    fn new() -> Self {
        let dir = TestDir::new();
        let mut session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
        session
            .messages
            .push(TranscriptMessage::user_text("please help"));
        Self {
            session: Arc::new(Mutex::new(session)),
            store: Arc::new(SessionStore::new(dir.join("sessions"))),
            engine: Arc::new(crate::test_support::regular_engine()),
            dir,
        }
    }

    /// Run one turn and return its result with every event it emitted.
    async fn run(
        &self,
        provider: Arc<dyn Provider>,
        change: impl FnOnce(&mut TurnSetup),
    ) -> (Result<TurnOutcome>, Vec<TurnEvent>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut setup = crate::test_support::turn_setup(
            provider,
            self.engine.clone(),
            self.dir.to_path_buf(),
            "claude-sonnet-4-5",
        );
        change(&mut setup);
        let result = run_turn_with_options(
            &setup,
            &mut *self.session.lock().await,
            self.store.as_ref(),
            tx.into(),
            TurnInput::Continue,
            RunTurnOptions::default(),
        )
        .await;
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        (result, events)
    }

    async fn messages(&self) -> Vec<TranscriptMessage> {
        self.session.lock().await.messages.clone()
    }

    /// The session as it sits on disk.
    async fn persisted(&self) -> SessionRecord {
        let id = self.session.lock().await.id.clone();
        self.store.load(&id).await.expect("session was saved")
    }
}

fn agent_with_max_tokens(max_tokens: Option<u32>) -> AgentDefinition {
    AgentDefinition {
        name: "worker".to_string(),
        label: "Worker".to_string(),
        description: String::new(),
        prompt: AgentPrompt::Text {
            text: "You are a worker.".to_string(),
        },
        model: AgentModelDefaults {
            max_tokens,
            ..Default::default()
        },
        tools: ToolCapability::All,
        permission: Default::default(),
        spawn: Default::default(),
        context: Default::default(),
        output_schema: None,
        limits: Default::default(),
        isolation: Default::default(),
    }
}

fn block_kinds(message: &TranscriptMessage) -> Vec<&'static str> {
    message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { .. } => "text",
            ContentBlock::Thinking { .. } => "thinking",
            ContentBlock::ToolUse { .. } => "tool_use",
            ContentBlock::ToolResult { .. } => "tool_result",
            _ => "other",
        })
        .collect()
}

// ---- output limit ---------------------------------------------------------

/// Regression: every request used to carry `max_tokens: 4096`, which cut
/// long answers short and broke mid-size file writes.
#[tokio::test]
async fn request_uses_the_resolved_output_limit_not_a_fixed_4096() {
    let harness = Harness::new();
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let options = |setup: &mut TurnSetup| {
        setup.model.output_limit = OutputLimit {
            default: Some(32_000),
            ceiling: Some(64_000),
        };
    };
    let (result, _) = harness.run(provider.clone(), options).await;
    result.expect("turn");
    assert_eq!(provider.requests()[0].max_tokens, Some(32_000));
}

#[tokio::test]
async fn request_leaves_the_limit_open_when_none_is_resolved() {
    let harness = Harness::new();
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let (result, _) = harness.run(provider.clone(), |_| {}).await;
    result.expect("turn");
    // The driver decides: omit it, or fall back where the API requires one.
    assert_eq!(provider.requests()[0].max_tokens, None);
}

#[tokio::test]
async fn agent_definition_limit_wins_but_never_exceeds_the_model_maximum() {
    let limit = OutputLimit {
        default: Some(32_000),
        ceiling: Some(64_000),
    };

    // The agent asks for less than the default: its value is used.
    let harness = Harness::new();
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let options = |setup: &mut TurnSetup| {
        setup.active_agent = Some(agent_with_max_tokens(Some(8_192)));
        setup.model.output_limit = limit;
    };
    harness
        .run(provider.clone(), options)
        .await
        .0
        .expect("turn");
    assert_eq!(provider.requests()[0].max_tokens, Some(8_192));

    // The agent asks for more than the default: still its value.
    let harness = Harness::new();
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let options = |setup: &mut TurnSetup| {
        setup.active_agent = Some(agent_with_max_tokens(Some(48_000)));
        setup.model.output_limit = limit;
    };
    harness
        .run(provider.clone(), options)
        .await
        .0
        .expect("turn");
    assert_eq!(provider.requests()[0].max_tokens, Some(48_000));

    // The agent asks for more than the model can produce: capped.
    let harness = Harness::new();
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let options = |setup: &mut TurnSetup| {
        setup.active_agent = Some(agent_with_max_tokens(Some(500_000)));
        setup.model.output_limit = limit;
    };
    harness
        .run(provider.clone(), options)
        .await
        .0
        .expect("turn");
    assert_eq!(provider.requests()[0].max_tokens, Some(64_000));

    // An agent without its own limit gets the per-model default.
    let harness = Harness::new();
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let options = |setup: &mut TurnSetup| {
        setup.active_agent = Some(agent_with_max_tokens(None));
        setup.model.output_limit = limit;
    };
    harness
        .run(provider.clone(), options)
        .await
        .0
        .expect("turn");
    assert_eq!(provider.requests()[0].max_tokens, Some(32_000));
}

// ---- usage accounting -----------------------------------------------------

/// Regression: the context figure was the last response's `input_tokens`
/// alone. It left out the reply, which is part of the next prompt.
#[tokio::test]
async fn context_figure_is_the_whole_prompt_plus_the_reply() {
    let harness = Harness::new();
    let usage = Usage {
        input_tokens: 9_312,
        output_tokens: 57,
        cache_creation_tokens: Some(300),
        cache_creation_estimated: false,
        cache_read_tokens: Some(9_000),
        reasoning_tokens: None,
    };
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(Some(usage))]]);
    let (result, events) = harness.run(provider, |_| {}).await;
    result.expect("turn");

    assert_eq!(harness.session.lock().await.last_context_tokens, 9_369);
    assert_eq!(harness.persisted().await.last_context_tokens, 9_369);
    let reported = events
        .iter()
        .find_map(|event| match event {
            TurnEvent::UsageUpdated {
                last_context_tokens,
                ..
            } => Some(*last_context_tokens),
            _ => None,
        })
        .expect("UsageUpdated event");
    assert_eq!(reported, 9_369);
}

fn priced(input: f64, output: f64) -> rb_schema::usage::ModelPricing {
    rb_schema::usage::ModelPricing::PerToken {
        input,
        output,
        cache_read: None,
        cache_write: None,
    }
}

fn plain_usage(input_tokens: u32, output_tokens: u32) -> Usage {
    Usage {
        input_tokens,
        output_tokens,
        ..Default::default()
    }
}

fn reported_cost(events: &[TurnEvent]) -> Option<f64> {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            TurnEvent::UsageUpdated { session_cost, .. } => Some(*session_cost),
            _ => None,
        })
        .expect("UsageUpdated event")
}

/// Each response is priced at the model that answered it. The cost is
/// persisted and sent with the usage, so a later model switch cannot reprice
/// what was already spent.
#[tokio::test]
async fn session_cost_is_summed_per_response_at_that_responses_price() {
    let harness = Harness::new();
    let first =
        ScriptedProvider::streams(vec![vec![text("a"), stop(Some(plain_usage(1_000_000, 0)))]]);
    let options = |setup: &mut TurnSetup| {
        setup.model.pricing = priced(3.0, 15.0);
    };
    let (result, events) = harness.run(first, options).await;
    result.expect("turn");
    assert_eq!(reported_cost(&events), Some(3.0));

    // The user switches to a model one tenth the price.
    let second =
        ScriptedProvider::streams(vec![vec![text("b"), stop(Some(plain_usage(1_000_000, 0)))]]);
    let options = |setup: &mut TurnSetup| {
        setup.model.pricing = priced(0.3, 1.5);
    };
    let (result, events) = harness.run(second, options).await;
    result.expect("turn");
    let cost = reported_cost(&events).unwrap();
    assert!((cost - 3.3).abs() < 1e-9, "{cost}");
    let saved = harness.persisted().await.cost_usd.unwrap();
    assert!((saved - 3.3).abs() < 1e-9, "{saved}");
}

/// The session keeps what each model used and cost, so a mid-session switch
/// shows which model the spend belongs to.
#[tokio::test]
async fn each_response_is_booked_under_the_model_that_answered() {
    let harness = Harness::new();
    let first =
        ScriptedProvider::streams(vec![vec![text("a"), stop(Some(plain_usage(1_000_000, 0)))]]);
    let (result, _) = harness
        .run(first, |setup| {
            setup.model.provider = "anthropic".into();
            setup.model.model = "big".into();
            setup.model.pricing = priced(3.0, 15.0);
        })
        .await;
    result.expect("turn");
    let second =
        ScriptedProvider::streams(vec![vec![text("b"), stop(Some(plain_usage(1_000_000, 0)))]]);
    let (result, _) = harness
        .run(second, |setup| {
            setup.model.provider = "anthropic".into();
            setup.model.model = "small".into();
            setup.model.pricing = priced(0.3, 1.5);
        })
        .await;
    result.expect("turn");

    let saved = harness.persisted().await;
    let [big, small] = saved.model_usage.as_slice() else {
        panic!("{:?}", saved.model_usage);
    };
    assert_eq!((big.model.as_str(), big.cost_usd), ("big", Some(3.0)));
    assert_eq!(big.usage.input_tokens, 1_000_000);
    assert_eq!(small.model, "small");
    assert!((small.cost_usd.unwrap() - 0.3).abs() < 1e-9);
    assert_eq!(saved.usage_total.input_tokens, 2_000_000);
}

#[tokio::test]
async fn a_response_that_cannot_be_priced_leaves_the_cost_unknown() {
    let harness = Harness::new();
    let provider =
        ScriptedProvider::streams(vec![vec![text("a"), stop(Some(plain_usage(1000, 10)))]]);
    // The default price is unknown.
    let (result, events) = harness.run(provider, |_| {}).await;
    result.expect("turn");
    assert_eq!(reported_cost(&events), None);
    assert_eq!(harness.persisted().await.cost_usd, None);
}

#[tokio::test]
async fn a_plan_response_adds_nothing_to_the_cost() {
    let harness = Harness::new();
    let provider =
        ScriptedProvider::streams(vec![vec![text("a"), stop(Some(plain_usage(1000, 10)))]]);
    let options = |setup: &mut TurnSetup| {
        setup.model.pricing = rb_schema::usage::ModelPricing::Subscription;
    };
    let (result, events) = harness.run(provider, options).await;
    result.expect("turn");
    assert_eq!(reported_cost(&events), Some(0.0));
}

/// A session saved before the cost figure existed holds usage nobody priced.
/// Showing only what is priced from here on would read as the whole bill.
#[tokio::test]
async fn a_session_saved_without_a_cost_stays_unpriced() {
    let harness = Harness::new();
    {
        let mut session = harness.session.lock().await;
        session.cost_usd = None;
        session.usage_total = plain_usage(5000, 100);
    }
    let provider =
        ScriptedProvider::streams(vec![vec![text("a"), stop(Some(plain_usage(1_000_000, 0)))]]);
    let options = |setup: &mut TurnSetup| {
        setup.model.pricing = priced(3.0, 15.0);
    };
    let (result, events) = harness.run(provider, options).await;
    result.expect("turn");
    assert_eq!(reported_cost(&events), None);
}

#[tokio::test]
async fn response_without_usage_keeps_the_previous_context_figure() {
    let harness = Harness::new();
    harness.session.lock().await.last_context_tokens = 4_200;
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let (result, _) = harness.run(provider, |_| {}).await;
    result.expect("turn");
    assert_eq!(harness.session.lock().await.last_context_tokens, 4_200);
}

// ---- retries --------------------------------------------------------------

#[tokio::test]
async fn a_retry_reaches_the_client_as_an_event_and_never_the_session() {
    let harness = Harness::new();
    let provider = ScriptedProvider::streams(vec![vec![
        Ok(ProviderEvent::Retry {
            attempt: 1,
            max_retries: 3,
            delay: Duration::from_secs(4),
            reason: "Anthropic is overloaded (HTTP 529): Overloaded".to_string(),
            cause: RetryCause::Overloaded,
            status: Some(529),
        }),
        Ok(ProviderEvent::MessageStart),
        text("here you go"),
        stop(None),
    ]]);
    let (result, events) = harness.run(provider, |_| {}).await;
    result.expect("turn");

    let retries: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::ProviderRetry {
                attempt,
                max_retries,
                cause,
                status,
                reason,
                delay_ms,
                retry_at,
            } => {
                // The deadline is the wait from when the event was made.
                assert!(*retry_at >= *delay_ms, "{retry_at}");
                Some((
                    *attempt,
                    *max_retries,
                    *cause,
                    *status,
                    reason.clone(),
                    *delay_ms,
                ))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        retries,
        vec![(
            1,
            3,
            RetryCause::Overloaded,
            Some(529),
            "Anthropic is overloaded (HTTP 529): Overloaded".to_string(),
            4_000
        )]
    );
    assert_eq!(system_lines(&events), Vec::<String>::new());

    // The wait is display only. The session holds the exchange and nothing
    // else, in memory and on disk.
    for messages in [harness.messages().await, harness.persisted().await.messages] {
        let roles: Vec<Role> = messages.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::User, Role::Assistant]);
    }
}

/// The lines a client would add to its transcript for the system.
fn system_lines(events: &[TurnEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::MessageAdded { message } if message.role == Role::System => {
                Some(format!("{:?}", message.content))
            }
            _ => None,
        })
        .collect()
}

/// The whole provider path: the `fake` kind answers three 429s and then the
/// reply, the real retry layer sends the request again each time, and the
/// turn reports each wait as an event and adds no line for any of them.
#[tokio::test]
async fn three_rate_limits_then_a_reply_leave_no_line_per_retry() {
    let harness = Harness::new();
    let mut spec = rb_providers::config::builtin_catalog()
        .into_iter()
        .next()
        .expect("a catalog entry");
    spec.name = "flaky".to_string();
    spec.kind = rb_providers::config::ProviderKind::parse("fake").unwrap();
    spec.options = serde_json::json!({
        "reply": "made it",
        "schedule": [429, 429, 429],
        "retry_after": 0,
    });
    let fake = rb_providers::fake::FakeProvider::new(&spec).expect("builds");
    let provider = Arc::new(RetryingProvider::new(Arc::new(fake), RetryPolicy::new(5)));
    let (result, events) = harness.run(provider, |_| {}).await;
    result.expect("turn");

    let attempts: Vec<(u32, RetryCause, Option<u16>)> = events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::ProviderRetry {
                attempt,
                cause,
                status,
                ..
            } => Some((*attempt, *cause, *status)),
            _ => None,
        })
        .collect();
    let limited = (RetryCause::RateLimited, Some(429));
    assert_eq!(
        attempts,
        vec![
            (1, limited.0, limited.1),
            (2, limited.0, limited.1),
            (3, limited.0, limited.1),
        ]
    );
    assert_eq!(system_lines(&events), Vec::<String>::new());
    let messages = harness.messages().await;
    let reply = messages.last().expect("the reply");
    assert_eq!(reply.role, Role::Assistant);
    assert_eq!(
        reply.content,
        vec![ContentBlock::Text {
            text: "made it".to_string()
        }]
    );
}

// ---- failed streams -------------------------------------------------------

fn connection_lost() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Connection,
        "connection to Anthropic failed: connection reset by peer",
    )
}

/// A stream that dies after the reply has started. The text the user
/// watched arrive is kept, tool calls are dropped, the failure is reported,
/// and the session stays valid for the next request.
#[tokio::test]
async fn failure_after_content_keeps_the_text_and_drops_every_tool_call() {
    let harness = Harness::new();
    let mut script = vec![Ok(ProviderEvent::MessageStart), text("Here is the plan. ")];
    // One finished tool call, then one cut off mid-arguments.
    script.extend(tool_call("call-done", "read_file", "{\"path\":\"a.txt\"}"));
    script.push(text("Reading more."));
    script.push(Ok(ProviderEvent::ToolUseStart {
        id: "call-partial".to_string(),
        name: "read_file".to_string(),
    }));
    script.push(Ok(ProviderEvent::ToolUseDelta {
        id: "call-partial".to_string(),
        partial_json: "{\"path\":\"b".to_string(),
    }));
    script.push(Err(connection_lost()));
    let provider = ScriptedProvider::streams(vec![script]);

    let (result, events) = harness.run(provider, |_| {}).await;

    // The user is told what happened and what was done about it.
    let error = result.expect_err("a failed stream fails the turn");
    assert_eq!(
        error.to_string(),
        "connection to Anthropic failed: connection reset by peer. \
         The reply was cut off. The part that arrived was kept. Send a message to continue."
    );
    assert_eq!(format!("{error:#}"), error.to_string());
    assert_eq!(
        error.downcast_ref::<ProviderError>().unwrap().kind,
        ProviderErrorKind::Connection
    );

    // The partial reply is in the transcript: both text runs, no tool call.
    let messages = harness.messages().await;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(block_kinds(&messages[1]), vec!["text", "text"]);

    // Nothing ran, and no tool result was invented.
    assert!(!events.iter().any(|event| matches!(
        event,
        TurnEvent::ToolExecuted { .. } | TurnEvent::ToolError { .. }
    )));
    // Clients got the kept part as a finished message.
    assert!(events.iter().any(|event| matches!(
        event,
        TurnEvent::AssistantMessageFinished { message } if message.id == messages[1].id
    )));

    // Disk matches memory.
    let persisted = harness.persisted().await;
    assert_eq!(persisted.messages.len(), 2);
    assert_eq!(block_kinds(&persisted.messages[1]), vec!["text", "text"]);
}

/// After a failed stream the next request must be one a provider accepts:
/// no tool call left without its result.
#[tokio::test]
async fn session_is_usable_after_a_failed_stream() {
    let harness = Harness::new();
    let mut failing = vec![text("Starting. ")];
    failing.extend(tool_call("call-1", "read_file", "{\"path\":\"a.txt\"}"));
    failing.push(Err(connection_lost()));
    let provider = ScriptedProvider::streams(vec![failing, vec![text("continuing"), stop(None)]]);

    let (first, _) = harness.run(provider.clone(), |_| {}).await;
    assert!(first.is_err());

    harness
        .session
        .lock()
        .await
        .messages
        .push(TranscriptMessage::user_text("continue"));
    let (second, _) = harness.run(provider.clone(), |_| {}).await;
    second.expect("the next turn runs");

    let request = provider.requests().pop().expect("second request");
    let roles: Vec<Role> = request.messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, vec![Role::User, Role::Assistant, Role::User]);
    assert!(
        !request
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .any(|block| matches!(block, ContentBlock::ToolUse { .. })),
        "a tool_use with no tool_result would be rejected"
    );

    // And as the Anthropic wire format: strictly alternating turns.
    let body = rb_providers::anthropic::anthropic_transform(&request, "claude-sonnet-4-5", None);
    let wire_roles: Vec<&str> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(wire_roles, vec!["user", "assistant", "user"]);
}

#[tokio::test]
async fn failure_before_any_content_records_nothing() {
    let harness = Harness::new();
    let provider = ScriptedProvider::streams(vec![vec![
        Ok(ProviderEvent::MessageStart),
        Err(ProviderError::new(
            ProviderErrorKind::Overloaded,
            "Anthropic is overloaded (HTTP 529) (gave up after 3 retries)",
        )),
    ]]);
    let (result, events) = harness.run(provider, |_| {}).await;

    // The error is reported as it came: there is no partial reply to
    // mention.
    assert_eq!(
        result.expect_err("the turn fails").to_string(),
        "Anthropic is overloaded (HTTP 529) (gave up after 3 retries)"
    );
    assert_eq!(harness.messages().await.len(), 1, "only the user message");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, TurnEvent::AssistantMessageFinished { .. }))
    );
}

/// A reply that had only started a tool call has nothing worth keeping.
#[tokio::test]
async fn failure_with_only_a_partial_tool_call_records_nothing() {
    let harness = Harness::new();
    let provider = ScriptedProvider::streams(vec![vec![
        Ok(ProviderEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "read_file".to_string(),
        }),
        Err(connection_lost()),
    ]]);
    let (result, _) = harness.run(provider, |_| {}).await;
    assert_eq!(
        result.expect_err("the turn fails").to_string(),
        "connection to Anthropic failed: connection reset by peer"
    );
    assert_eq!(harness.messages().await.len(), 1);
}

/// Reasoning that arrived before the failure is kept alongside the text.
#[tokio::test]
async fn failure_after_reasoning_keeps_the_reasoning() {
    let harness = Harness::new();
    let provider = ScriptedProvider::streams(vec![vec![
        Ok(ProviderEvent::ThinkingDelta {
            text: "let me think".to_string(),
        }),
        Err(ProviderError::idle_timeout(
            "Anthropic",
            Duration::from_secs(300),
        )),
    ]]);
    let (result, _) = harness.run(provider, |_| {}).await;
    let error = result.expect_err("the turn fails");
    assert_eq!(
        error.to_string(),
        "no data from Anthropic for 300s, so the request was abandoned \
         (limit: `rb.opt.transport.stream_idle_timeout_secs`). \
         The reply was cut off. The part that arrived was kept. Send a message to continue."
    );
    let messages = harness.messages().await;
    assert_eq!(block_kinds(&messages[1]), vec!["thinking"]);
}

// ---- reasoning --------------------------------------------------------------

/// The effort sent is the session's own choice, then the agent
/// definition's, then the config default the caller passes.
#[tokio::test]
async fn reasoning_effort_comes_from_session_then_agent_then_config() {
    use rb_providers::ReasoningEffort;
    let mut agent = agent_with_max_tokens(None);
    agent.model.reasoning_effort = Some(ReasoningEffort::Low);
    let cases = [
        (None, None, ReasoningEffort::High),
        (None, Some(agent.clone()), ReasoningEffort::Low),
        (
            Some(ReasoningEffort::Off),
            Some(agent.clone()),
            ReasoningEffort::Off,
        ),
    ];
    for (session_effort, active_agent, expected) in cases {
        let harness = Harness::new();
        harness.session.lock().await.reasoning_effort = session_effort;
        let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
        let options = |setup: &mut TurnSetup| {
            setup.active_agent = active_agent;
            setup.model.reasoning_effort = ReasoningEffort::High;
        };
        let (result, _) = harness.run(provider.clone(), options).await;
        result.expect("turn");
        assert_eq!(provider.requests()[0].reasoning_effort, expected);
    }
}

/// The model's rules from the user's Lua bound the effort a request carries:
/// its `default_effort` stands in for the config default, its `efforts` clamp
/// the result, and `thinking` decides whether `off` can go out. A choice of
/// the session or the agent is clamped too, but not replaced.
#[tokio::test]
async fn the_models_effort_policy_bounds_the_effort_sent() {
    use rb_providers::ReasoningEffort::*;
    use rb_providers::models::overrides::{EffortPolicy, Thinking};
    let policy = |efforts: Option<Vec<_>>, default, thinking| {
        Some(EffortPolicy {
            efforts,
            default_effort: default,
            effort_names: None,
            thinking,
        })
    };
    let cases = [
        // Nothing chosen: the model's default beats the config's.
        (None, policy(None, Some(Low), None), Low),
        // Chosen above what the model takes: the nearest level it takes.
        (
            Some(Max),
            policy(Some(vec![Low, Medium, High]), None, None),
            High,
        ),
        // The config default is clamped as well.
        (None, policy(Some(vec![Low, Medium]), None, None), Medium),
        // `thinking = "always"` never sends off, `"never"` always does.
        (Some(Off), policy(None, None, Some(Thinking::Always)), Low),
        (Some(High), policy(None, None, Some(Thinking::Never)), Off),
        (Some(Off), None, Off),
    ];
    for (session_effort, effort_policy, expected) in cases {
        let harness = Harness::new();
        harness.session.lock().await.reasoning_effort = session_effort;
        let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
        let options = |setup: &mut TurnSetup| {
            setup.model.reasoning_effort = High;
            setup.model.effort_policy = effort_policy;
        };
        let (result, _) = harness.run(provider.clone(), options).await;
        result.expect("turn");
        assert_eq!(provider.requests()[0].reasoning_effort, expected);
    }
}

/// A finished reasoning block is stored once, in arrival order, with the
/// text the provider handed over and its opaque parts.
#[tokio::test]
async fn finished_reasoning_blocks_are_stored_in_order() {
    use rb_providers::ReasoningReplay;
    let harness = Harness::new();
    let mut script = vec![
        Ok(ProviderEvent::ThinkingDelta {
            text: "Plan".to_string(),
        }),
        Ok(ProviderEvent::ThinkingDone {
            text: "Plan".to_string(),
            signature: Some("sig-1".to_string()),
            replay: None,
        }),
        text("Reading."),
        // A block with no streamed text, as with omitted display.
        Ok(ProviderEvent::ThinkingDone {
            text: String::new(),
            signature: None,
            replay: Some(ReasoningReplay::AnthropicRedacted {
                data: "opaque".to_string(),
            }),
        }),
    ];
    script.push(stop(None));
    let provider = ScriptedProvider::streams(vec![script]);
    let (result, events) = harness.run(provider, |_| {}).await;
    result.expect("turn");

    let messages = harness.messages().await;
    assert_eq!(
        block_kinds(&messages[1]),
        vec!["thinking", "text", "thinking"],
        "{:?}",
        messages[1].content
    );
    assert!(matches!(
        &messages[1].content[0],
        ContentBlock::Thinking { text, signature: Some(sig), replay: None }
            if text == "Plan" && sig == "sig-1"
    ));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TurnEvent::AssistantThinkingDelta { text } if text == "Plan"))
    );
}

/// Which stream parser a [`FixtureProvider`] runs its bodies through.
#[derive(Clone, Copy)]
enum FixtureApi {
    Anthropic,
    Codex,
}

/// A provider that answers each request with a recorded SSE body, run
/// through the real stream parser, and records the requests it was sent.
struct FixtureProvider {
    api: FixtureApi,
    bodies: Vec<String>,
    requests: std::sync::Mutex<Vec<rb_providers::ProviderRequest>>,
}

impl FixtureProvider {
    fn new(api: FixtureApi, bodies: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            api,
            bodies,
            requests: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<rb_providers::ProviderRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Provider for FixtureProvider {
    async fn send(
        &self,
        request: rb_providers::ProviderRequest,
    ) -> Result<rb_providers::ProviderEventStream> {
        let call = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request);
            requests.len() - 1
        };
        let body = self.bodies[call.min(self.bodies.len() - 1)].clone();
        let response: reqwest::Response =
            http::Response::new(reqwest::Body::from(body.into_bytes())).into();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let api = self.api;
        tokio::spawn(async move {
            let result = match api {
                FixtureApi::Anthropic => {
                    rb_providers::testing::parse_anthropic_sse(response, &tx, None).await
                }
                FixtureApi::Codex => {
                    rb_providers::testing::parse_codex_sse(response, &tx, None).await
                }
            };
            if let Err(err) = result {
                let _ = tx.send(Err(err));
            }
        });
        Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
    }
}

fn sse(event: &str, data: serde_json::Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// The signature Anthropic sent, split across two deltas as streams do.
const SIGNATURE: &str = "EqQBCgIYAhIM1gbcDa9GJwZA2b+/Wn0=";

/// An Anthropic reply that thinks, has part of its reasoning redacted, and
/// calls a tool.
fn anthropic_thinking_tool_reply() -> String {
    use serde_json::json;
    let (sig_a, sig_b) = SIGNATURE.split_at(10);
    [
        sse(
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_1", "type": "message",
                "role": "assistant", "content": [], "usage": {"input_tokens": 10, "output_tokens": 1}}}),
        ),
        sse(
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        ),
        sse(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "The user wants a.txt.\n"}}),
        ),
        sse(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "I'll read it — \"quoted\" ✓"}}),
        ),
        sse(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": sig_a}}),
        ),
        sse(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": sig_b}}),
        ),
        sse(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        sse(
            "content_block_start",
            json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix/LafPsn4a"}}),
        ),
        sse(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 1}),
        ),
        sse(
            "content_block_start",
            json!({"type": "content_block_start", "index": 2,
                "content_block": {"type": "tool_use", "id": "toolu_01A", "name": "read_file", "input": {}}}),
        ),
        sse(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a.txt\"}"}}),
        ),
        sse(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 2}),
        ),
        sse(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                "usage": {"output_tokens": 80}}),
        ),
        sse("message_stop", json!({"type": "message_stop"})),
    ]
    .concat()
}

fn anthropic_text_reply(text: &str) -> String {
    use serde_json::json;
    [
        sse(
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_2", "type": "message",
                "role": "assistant", "content": [], "usage": {"input_tokens": 50, "output_tokens": 1}}}),
        ),
        sse(
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        sse(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        ),
        sse(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        sse(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        ),
        sse("message_stop", json!({"type": "message_stop"})),
    ]
    .concat()
}

/// The thinking blocks of a tool loop go back in the next request exactly
/// as the API returned them: same text, same signature, same order, and the
/// redacted block with its data. Checked against the request the loop
/// really built, and again after the session is saved and loaded.
#[tokio::test]
async fn anthropic_thinking_round_trips_byte_exact_through_a_tool_loop() {
    let harness = Harness::new();
    let provider = FixtureProvider::new(
        FixtureApi::Anthropic,
        vec![
            anthropic_thinking_tool_reply(),
            anthropic_text_reply("done"),
        ],
    );
    let (result, _) = harness.run(provider.clone(), |_| {}).await;
    result.expect("turn");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "the tool loop sent a second request");

    // The blocks as the non-streaming API would have returned them.
    let expected = [
        serde_json::json!({
            "type": "thinking",
            "thinking": "The user wants a.txt.\nI'll read it — \"quoted\" ✓",
            "signature": SIGNATURE,
        }),
        serde_json::json!({"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix/LafPsn4a"}),
    ];
    let echoed = |request: &rb_providers::ProviderRequest| {
        let body = rb_providers::anthropic::anthropic_transform(request, "claude-opus-5-5", None);
        let assistant = body["messages"][1].clone();
        assert_eq!(assistant["role"], "assistant");
        assistant["content"].as_array().unwrap().clone()
    };
    let content = echoed(&requests[1]);
    assert_eq!(content.len(), 3, "{content:?}");
    for (sent, want) in content.iter().zip(&expected) {
        assert_eq!(
            serde_json::to_string(sent).unwrap(),
            serde_json::to_string(want).unwrap()
        );
    }
    assert_eq!(content[2]["type"], "tool_use");
    assert_eq!(content[2]["id"], "toolu_01A");

    // A resumed session sends the same bytes.
    let persisted = harness.persisted().await;
    let mut resumed = requests[1].clone();
    resumed.messages = persisted
        .messages
        .iter()
        .filter(|m| !matches!(m.role, Role::System))
        .map(|m| rb_providers::ProviderMessage {
            role: m.role,
            content: m.content.clone(),
        })
        .collect();
    assert_eq!(
        serde_json::to_string(&echoed(&resumed)).unwrap(),
        serde_json::to_string(&content).unwrap()
    );
}

/// The Codex reasoning item of a tool loop goes back in the next request
/// exactly as the backend sent it, ahead of the call it led to.
#[tokio::test]
async fn codex_reasoning_item_round_trips_byte_exact_through_a_tool_loop() {
    use serde_json::json;
    let codex_sse = |data: serde_json::Value| {
        let name = data["type"].as_str().unwrap().to_string();
        sse(&name, data)
    };
    let item = json!({
        "type": "reasoning",
        "id": "rs_0a1",
        "summary": [{"type": "summary_text", "text": "**Reading a.txt**\n\nThe user asked for it."}],
        "encrypted_content": "gAAAAABo9_opaque+/=="
    });
    let completed = |status: &str| {
        codex_sse(json!({"type": format!("response.{status}"),
            "response": {"id": "resp_1", "status": status,
                "usage": {"input_tokens": 20, "output_tokens": 30,
                    "output_tokens_details": {"reasoning_tokens": 12}}}}))
    };
    let first = [
        codex_sse(json!({"type": "response.reasoning_summary_part.added",
            "item_id": "rs_0a1", "summary_index": 0, "part": {"type": "summary_text", "text": ""}})),
        codex_sse(json!({"type": "response.reasoning_summary_text.delta",
            "item_id": "rs_0a1", "summary_index": 0,
            "delta": "**Reading a.txt**\n\nThe user asked for it."})),
        codex_sse(json!({"type": "response.output_item.done", "item": item.clone()})),
        codex_sse(json!({"type": "response.output_item.done",
            "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                "name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}})),
        completed("completed"),
    ]
    .concat();
    let second = [
        codex_sse(json!({"type": "response.output_text.delta", "delta": "done"})),
        completed("completed"),
    ]
    .concat();

    let harness = Harness::new();
    let provider = FixtureProvider::new(FixtureApi::Codex, vec![first, second]);
    let (result, events) = harness.run(provider.clone(), |_| {}).await;
    result.expect("turn");
    assert!(events.iter().any(|e| matches!(
        e,
        TurnEvent::AssistantThinkingDelta { text } if text.starts_with("**Reading a.txt**")
    )));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let body = rb_providers::testing::build_codex_body(&requests[1], None, None);
    let input = body["input"].as_array().unwrap();
    let reasoning_at = input
        .iter()
        .position(|i| i["type"] == "reasoning")
        .expect("the reasoning item is sent back");
    assert_eq!(
        serde_json::to_string(&input[reasoning_at]).unwrap(),
        serde_json::to_string(&item).unwrap()
    );
    assert_eq!(input[reasoning_at + 1]["type"], "function_call");
    assert_eq!(input[reasoning_at + 1]["call_id"], "call_1");
}
