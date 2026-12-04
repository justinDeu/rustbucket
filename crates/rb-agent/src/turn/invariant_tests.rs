//! Two invariants every request of a session keeps, checked on the requests
//! a scripted provider records:
//!
//! - Prefix: a request is the previous request with content appended. The
//!   system blocks and the tools are the same bytes and the messages start
//!   with the previous request's messages. The provider's prompt cache
//!   depends on it. A compaction resets the chain on purpose: the request
//!   after a boundary starts from the summary. So does clearing old tool
//!   outputs, from the first output it clears. A session reloaded from its
//!   log builds the same request it would have built before the reload.
//! - Pairing: every `tool_use` in a request has exactly one `tool_result`
//!   after it, and every result answers a call before it.

use super::{AskPolicy, RunTurnOptions, TurnInput, TurnLimits, TurnOutcome, TurnSetup};
use crate::context::CompactingPolicy;
use crate::context::compact::{CompactionContext, CompactionOutcome, CompactionSettings, compact};
use crate::session::SessionRecord;
use crate::session::store::SessionStore;
use rb_providers::testing::{Item, ScriptedProvider, stop, text, tool_call};
use rb_providers::{OutputLimit, ProviderMessage, ProviderRequest};
use rb_schema::transcript::CompactionTrigger;
use rb_schema::transcript::{ContentBlock, TranscriptMessage};
use rb_tools::read_file::ReadFileTool;
use rb_tools::{AllowAll, Tool, ToolSet};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

#[tokio::test]
async fn a_boundary_stop_saves_without_requesting_provider() {
    let mut rig = Rig::new();
    let provider = ScriptedProvider::streams(vec![reply(vec![text("must not run")])]);
    let setup = rig.setup(provider.clone());
    let outcome = super::run_turn_with_options(
        &setup,
        &mut rig.session,
        &rig.store,
        tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>()
            .0
            .into(),
        TurnInput::Continue,
        RunTurnOptions {
            boundary_stop: Some(Arc::new(std::sync::atomic::AtomicBool::new(true))),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed {
        stop_reason: rb_providers::StopReason::Other(reason),
    } if reason == super::HANDOFF_STOP));
    assert!(provider.requests().is_empty());
    let saved = rig.store.load(&rig.session.id).await.unwrap();
    assert!(saved.parked.is_none());
    assert!(saved.owner_inputs.is_empty());
}

#[tokio::test]
async fn a_parked_session_makes_no_request() {
    let mut rig = Rig::new();
    let provider = ScriptedProvider::streams(vec![reply(vec![text("must not run")])]);
    let setup = rig.setup(provider.clone());
    rig.session.parked = Some(rb_schema::session::ParkedCall {
        call_id: "reload-1".into(),
        since: 1,
        generation: None,
    });
    let outcome = super::run_turn_with_options(
        &setup,
        &mut rig.session,
        &rig.store,
        tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>()
            .0
            .into(),
        TurnInput::Continue,
        RunTurnOptions::default(),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed {
        stop_reason: rb_providers::StopReason::Other(reason),
    } if reason == super::PARK_STOP));
    assert!(provider.requests().is_empty());
    let saved = rig.store.load(&rig.session.id).await.unwrap();
    assert_eq!(saved.parked.unwrap().call_id, "reload-1");
}

/// A request as the bytes that matter to the cache: the system blocks, the
/// tools, and each message.
struct Wire {
    system: String,
    tools: String,
    messages: Vec<String>,
}

fn wire(request: &ProviderRequest) -> Wire {
    let system = request
        .system
        .iter()
        .map(|block| format!("{}|{}", block.cache, block.text))
        .collect::<Vec<_>>()
        .join("\n");
    Wire {
        system,
        tools: serde_json::to_string(&request.tools).expect("tools serialize"),
        messages: request.messages.iter().map(wire_message).collect(),
    }
}

fn wire_message(message: &ProviderMessage) -> String {
    format!(
        "{:?}:{}",
        message.role,
        serde_json::to_string(&message.content).expect("content serializes")
    )
}

/// Each request is the one before it with content appended.
fn assert_prefix_chain(requests: &[ProviderRequest]) {
    for (n, pair) in requests.windows(2).enumerate() {
        let (before, after) = (wire(&pair[0]), wire(&pair[1]));
        assert_eq!(before.system, after.system, "system of request {}", n + 1);
        assert_eq!(before.tools, after.tools, "tools of request {}", n + 1);
        assert!(
            after.messages.len() >= before.messages.len()
                && after.messages[..before.messages.len()] == before.messages[..],
            "request {} does not extend request {n}:\n{:#?}\n---\n{:#?}",
            n + 1,
            before.messages,
            after.messages
        );
    }
}

/// Every call in the request has exactly one result after it, and every
/// result answers a call before it.
fn assert_paired(request: &ProviderRequest) {
    let mut open: HashSet<&str> = HashSet::new();
    let mut answered: HashSet<&str> = HashSet::new();
    for block in request.messages.iter().flat_map(|m| m.content.iter()) {
        match block {
            ContentBlock::ToolUse { id, .. } => {
                assert!(
                    !answered.contains(id.as_str()) && open.insert(id),
                    "call {id} made twice"
                );
            }
            ContentBlock::ToolResult { tool_use_id, .. } => {
                assert!(
                    open.remove(tool_use_id.as_str()),
                    "result for {tool_use_id} answers no open call"
                );
                answered.insert(tool_use_id);
            }
            _ => {}
        }
    }
    assert!(open.is_empty(), "calls without a result: {open:?}");
}

fn reply(items: Vec<Item>) -> Vec<Item> {
    let mut items = items;
    items.push(stop(None));
    items
}

fn read(id: &str, path: &str) -> Vec<Item> {
    tool_call(id, "read_file", &format!("{{\"path\":\"{path}\"}}"))
}

struct Rig {
    _dir: tempfile::TempDir,
    work: PathBuf,
    store: SessionStore,
    session: SessionRecord,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = std::fs::canonicalize(dir.path()).unwrap().join("work");
        std::fs::create_dir_all(work.join(".git")).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(work.join(name), format!("contents of {name}")).unwrap();
        }
        Self {
            store: SessionStore::new(dir.path().join("sessions")),
            session: SessionRecord::new("scripted", "m", &work.to_string_lossy()),
            work,
            _dir: dir,
        }
    }

    fn setup(&self, provider: Arc<ScriptedProvider>) -> TurnSetup {
        let mut setup = crate::test_support::turn_setup(
            provider,
            Arc::new(crate::test_support::regular_engine()),
            self.work.clone(),
            "m",
        );
        setup.gate = Arc::new(AllowAll);
        setup.ask = AskPolicy::Deny;
        setup.session_id = self.session.id.clone();
        setup.tools = [Arc::new(ReadFileTool::new()) as Arc<dyn Tool>]
            .into_iter()
            .collect::<ToolSet>();
        setup
    }

    async fn turn(
        &mut self,
        setup: &TurnSetup,
        user: &str,
        options: RunTurnOptions,
    ) -> TurnOutcome {
        self.session
            .messages
            .push(TranscriptMessage::user_text(user));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
        super::run_turn_with_options(
            setup,
            &mut self.session,
            &self.store,
            tx.into(),
            TurnInput::Continue,
            options,
        )
        .await
        .expect("turn")
    }
}

/// A queue holding one job notice.
fn one_notice() -> crate::inject::InjectQueue {
    let queue = crate::inject::InjectQueue::new();
    queue.push(
        rb_schema::hook::Note::core(rb_schema::hook::NoteSpec::new(
            "job.job_1",
            "<job id=\"job_1\" status=\"exited\">built</job>",
        )),
        false,
    );
    queue
}

// Tool rounds, parallel calls, a job notice, a stop at `max_turns` and the
// turns after it: every request extends the one before and answers every
// call.
#[tokio::test]
async fn every_request_extends_the_last_and_answers_every_call() {
    let mut rig = Rig::new();
    let provider = ScriptedProvider::streams(vec![
        // Turn 1: a call, two calls at once, then an answer.
        reply(read("c1", "a.txt")),
        reply([read("c2", "b.txt"), read("c3", "c.txt")].concat()),
        reply(vec![text("read all three")]),
        // Turn 2, with a job notice: a call, then an answer.
        reply(read("c4", "a.txt")),
        reply(vec![text("the job built")]),
        // Turn 3 stops at its one answer, which made a call.
        reply(read("c5", "b.txt")),
        // Turn 4 goes on from there.
        reply(vec![text("done")]),
    ]);
    let setup = rig.setup(provider.clone());

    rig.turn(&setup, "read the files", RunTurnOptions::default())
        .await;
    rig.turn(
        &setup,
        "and the job?",
        RunTurnOptions {
            inject: super::InjectOptions {
                queue: Some(one_notice()),
                ..Default::default()
            },
            ..RunTurnOptions::default()
        },
    )
    .await;
    let capped = TurnSetup {
        limits: TurnLimits { max_turns: Some(1) },
        ..setup.clone()
    };
    let outcome = rig
        .turn(&capped, "one more", RunTurnOptions::default())
        .await;
    assert!(
        matches!(
            &outcome,
            TurnOutcome::Completed {
                stop_reason: rb_providers::StopReason::Other(reason)
            } if reason == "max_turns"
        ),
        "{outcome:?}"
    );
    rig.turn(&setup, "finish", RunTurnOptions::default()).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 7);
    assert_prefix_chain(&requests);
    for request in &requests {
        assert_paired(request);
        // Every request names the conversation, for the provider's cache.
        assert_eq!(request.session_id.as_deref(), Some(rig.session.id.as_str()));
    }
    // The notice went out, as an appended message.
    assert!(
        requests[3]
            .messages
            .iter()
            .any(|m| wire_message(m).contains("job_1"))
    );
}

/// The request the loop would send next for a top-level session with no
/// jobs.
async fn build(
    setup: &TurnSetup,
    cwd: &std::path::Path,
    session: &SessionRecord,
) -> ProviderRequest {
    let mut session = session.clone();
    super::request::build_request(
        &mut session,
        &setup.tools,
        cwd,
        "p",
        "m",
        None,
        &setup.prompt,
        setup.context.as_ref(),
        None,
    )
    .await
}

fn compaction_settings() -> CompactionSettings {
    CompactionSettings {
        auto: false,
        threshold: 0.85,
        keep_recent_tokens: 20,
        summary_model: None,
        context_window: Some(100_000),
        summary_context_window: None,
        summary_output_limit: OutputLimit::default(),
        limits: Default::default(),
    }
}

// A compaction resets the chain: the next request starts from the summary,
// and the chain holds again from there. A session reloaded from its log
// after the compaction builds the request the live session builds.
#[tokio::test]
async fn compaction_resets_the_chain_and_a_reload_rebuilds_the_same_request() {
    let mut rig = Rig::new();
    let provider = ScriptedProvider::streams(vec![
        reply(read("c1", "a.txt")),
        reply(vec![text("a is fine")]),
        reply(read("c2", "b.txt")),
        reply(vec![text("b is fine")]),
        // After the compaction.
        reply(read("c3", "c.txt")),
        reply(vec![text("c is fine")]),
    ]);
    let mut setup = rig.setup(provider.clone());
    setup.context = Arc::new(CompactingPolicy {
        settings: compaction_settings(),
    });

    rig.turn(&setup, "look at a", RunTurnOptions::default())
        .await;
    rig.turn(&setup, "look at b", RunTurnOptions::default())
        .await;
    let before = provider.requests().len();

    // A manual compaction between turns, as `/compact` runs it.
    let summarizer = ScriptedProvider::streams(vec![reply(vec![text("## Goal\nread files")])]);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
    let sink: super::EventSink = tx.into();
    let ctx = CompactionContext {
        provider: summarizer.as_ref(),
        store: &rig.store,
        sink: &sink,
        cancel: None,
        session_provider: "p",
        session_model: "m",
        config_dir: None,
        project_files: false,
        cwd: &rig.work,
        reserve: None,
        prompt: None,
        pricing: &Default::default(),
    };
    let outcome = compact(
        &ctx,
        &compaction_settings(),
        &mut rig.session,
        CompactionTrigger::Manual,
        None,
    )
    .await
    .expect("compaction saves");
    assert_eq!(outcome, CompactionOutcome::Compacted);

    rig.turn(&setup, "look at c", RunTurnOptions::default())
        .await;
    let requests = provider.requests();
    assert_eq!(requests.len(), before + 2);
    assert_prefix_chain(&requests[..before]);
    assert_prefix_chain(&requests[before..]);
    for request in &requests {
        assert_paired(request);
    }
    // The chain broke where it should: the request after the boundary starts
    // from the summary, not from the first message.
    assert_ne!(
        wire_message(&requests[before].messages[0]),
        wire_message(&requests[0].messages[0])
    );
    assert!(wire_message(&requests[before].messages[0]).contains("read files"));

    // The next request, built from the live session and from the session
    // read back from its log, is the same bytes.
    rig.session
        .messages
        .push(TranscriptMessage::user_text("and now?"));
    rig.store.save(&rig.session).await.expect("save");
    let reloaded = rig.store.load(&rig.session.id).await.expect("load");
    let live = wire(&build(&setup, &rig.work, &rig.session).await);
    let again = wire(&build(&setup, &rig.work, &reloaded).await);
    assert_eq!(live.system, again.system);
    assert_eq!(live.tools, again.tools);
    assert_eq!(live.messages, again.messages);
    // And it extends the last request the provider saw.
    let next = build(&setup, &rig.work, &rig.session).await;
    assert_prefix_chain(&[requests[requests.len() - 1].clone(), next]);
}

// Notes are stored as they went out and replayed from the log: a session
// read back sends every earlier note as the same bytes, in the same render,
// and the producers are not asked again for past requests.
#[tokio::test]
async fn a_reloaded_session_replays_its_notes_byte_for_byte() {
    let mut rig = Rig::new();
    rig.session.model_name = "claude-opus-5-5".to_string();
    let queue = crate::inject::InjectQueue::new();
    queue.push(
        rb_schema::hook::Note::core(
            rb_schema::hook::NoteSpec::new("job.job_1", "The build finished.").kind("job"),
        ),
        false,
    );
    let provider = ScriptedProvider::streams(vec![
        reply(read("c1", "a.txt")),
        reply(vec![text("read it")]),
    ]);
    let setup = rig.setup(provider.clone());
    let options = || RunTurnOptions {
        inject: super::InjectOptions {
            queue: Some(queue.clone()),
            caps: Some(rb_providers::ModelCaps {
                system_messages: true,
                system_clear_at: true,
            }),
            ..Default::default()
        },
        ..RunTurnOptions::default()
    };
    rig.turn(&setup, "read a", options()).await;
    queue.push(
        rb_schema::hook::Note::core(rb_schema::hook::NoteSpec::new("job.job_2", "Tests passed.")),
        false,
    );
    rig.turn(&setup, "and the tests?", options()).await;
    assert!(
        rig.session
            .messages
            .iter()
            .filter(|m| m.role == rb_schema::transcript::Role::Note)
            .count()
            >= 2
    );

    rig.session
        .messages
        .push(TranscriptMessage::user_text("anything else?"));
    rig.store.save(&rig.session).await.expect("save");
    let reloaded = rig.store.load(&rig.session.id).await.expect("load");
    assert_eq!(reloaded.note_render, rig.session.note_render);

    let render = |session: &SessionRecord, request: ProviderRequest| {
        let mut request = request;
        request.note_render = super::notes::note_render(session, "claude-opus-5-5", None);
        request.note_clear_at = true;
        rb_providers::anthropic::anthropic_transform(&request, "claude-opus-5-5", None)
    };
    let live = build(&setup, &rig.work, &rig.session).await;
    let again = build(&setup, &rig.work, &reloaded).await;
    assert_eq!(wire(&live).messages, wire(&again).messages);
    assert_eq!(
        render(&rig.session, live).to_string(),
        render(&reloaded, again).to_string()
    );
}

// Clearing old tool outputs resets the chain where it happens, as a
// boundary does, and holds again from there. The stored results are not
// touched. A session reloaded from its log builds the request the live one
// builds, down to the bytes the Anthropic driver puts on the wire.
#[tokio::test]
async fn a_clear_resets_the_chain_and_a_reload_rebuilds_the_same_request() {
    let mut rig = Rig::new();
    for name in ["big1.txt", "big2.txt"] {
        // Short lines: the read tool cuts a long one.
        std::fs::write(
            rig.work.join(name),
            format!("{}\n", "x".repeat(99)).repeat(40),
        )
        .unwrap();
    }
    let provider = ScriptedProvider::streams(vec![
        reply(read("c1", "big1.txt")),
        reply(vec![text("one is fine")]),
        reply(read("c2", "big2.txt")),
        reply(vec![text("two is fine")]),
        // After the clear.
        reply(read("c3", "c.txt")),
        reply(vec![text("c is fine")]),
    ]);
    let mut setup = rig.setup(provider.clone());
    // A 2000 token window: usable 1500, a protected budget of 375 tokens, a
    // clear must free 187 and bring the context under 1275.
    let settings = CompactionSettings {
        auto: true,
        context_window: Some(2_000),
        ..compaction_settings()
    };
    setup.context = Arc::new(CompactingPolicy {
        settings: settings.clone(),
    });

    rig.turn(&setup, "look at one", RunTurnOptions::default())
        .await;
    rig.turn(&setup, "look at two", RunTurnOptions::default())
        .await;
    let before = provider.requests().len();
    let stored: Vec<TranscriptMessage> = rig.session.messages.clone();

    // The scripted replies report no usage, so say what the provider would.
    rig.session.last_context_tokens = 2_500;
    let summarizer = ScriptedProvider::streams(vec![reply(vec![text("never asked")])]);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<rb_schema::event::TurnEvent>();
    let sink: super::EventSink = tx.into();
    let ctx = CompactionContext {
        provider: summarizer.as_ref(),
        store: &rig.store,
        sink: &sink,
        cancel: None,
        session_provider: "p",
        session_model: "m",
        config_dir: None,
        project_files: false,
        cwd: &rig.work,
        reserve: None,
        prompt: None,
        pricing: &Default::default(),
    };
    let outcome = compact(
        &ctx,
        &settings,
        &mut rig.session,
        CompactionTrigger::Auto,
        None,
    )
    .await
    .expect("compaction saves");
    assert_eq!(outcome, CompactionOutcome::Cleared);
    assert_eq!(summarizer.calls(), 0);
    assert_eq!(rig.session.messages[..stored.len()], stored[..]);

    rig.turn(&setup, "look at c", RunTurnOptions::default())
        .await;
    let requests = provider.requests();
    assert_eq!(requests.len(), before + 2);
    assert_prefix_chain(&requests[..before]);
    assert_prefix_chain(&requests[before..]);
    for request in &requests {
        assert_paired(request);
    }
    // The chain broke at the first cleared result: the request after the
    // clear is not an extension of the one before it.
    let (last_before, first_after) = (wire(&requests[before - 1]), wire(&requests[before]));
    assert_ne!(
        last_before.messages[..],
        first_after.messages[..last_before.messages.len()]
    );
    let cleared: Vec<&str> = requests[before]
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                cleared_at: Some(_),
                ..
            } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(cleared, ["c1", "c2"]);

    // The next request, built from the live session and from the session
    // read back from its log, is the same bytes, and the driver sends the
    // placeholder where the outputs were.
    rig.session
        .messages
        .push(TranscriptMessage::user_text("and now?"));
    rig.store.save(&rig.session).await.expect("save");
    let reloaded = rig.store.load(&rig.session.id).await.expect("load");
    let live = build(&setup, &rig.work, &rig.session).await;
    let again = build(&setup, &rig.work, &reloaded).await;
    let (live_wire, again_wire) = (wire(&live), wire(&again));
    assert_eq!(live_wire.system, again_wire.system);
    assert_eq!(live_wire.tools, again_wire.tools);
    assert_eq!(live_wire.messages, again_wire.messages);
    let sent =
        rb_providers::anthropic::anthropic_transform(&live, "claude-opus-5-5", None).to_string();
    assert_eq!(
        sent,
        rb_providers::anthropic::anthropic_transform(&again, "claude-opus-5-5", None).to_string()
    );
    assert_eq!(sent.matches("[Old tool result content cleared]").count(), 2);
    assert!(!sent.contains(&"x".repeat(100)));
    assert_prefix_chain(&[requests[requests.len() - 1].clone(), live]);
}

/// A reply that says it is not over, as a Responses reply with
/// `end_turn: false`.
fn paused(words: &str) -> Vec<Item> {
    vec![
        text(words),
        Ok(rb_providers::ProviderEvent::MessageStop {
            stop_reason: rb_providers::StopReason::PauseTurn,
            usage: None,
        }),
    ]
}

// A paused reply is sent back as it stands and the model goes on, as the
// codex CLI does; the turn ends on the reply that says it is over.
#[tokio::test]
async fn a_paused_reply_is_sent_back_and_the_turn_goes_on() {
    let mut rig = Rig::new();
    let provider =
        ScriptedProvider::streams(vec![paused("part one"), reply(vec![text("part two")])]);
    let setup = rig.setup(provider.clone());

    let outcome = rig.turn(&setup, "go", RunTurnOptions::default()).await;

    assert!(
        matches!(
            &outcome,
            TurnOutcome::Completed {
                stop_reason: rb_providers::StopReason::EndTurn
            }
        ),
        "{outcome:?}"
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_prefix_chain(&requests);
    // The second request ends with the paused reply itself.
    let last = requests[1].messages.last().expect("a message");
    assert_eq!(last.role, rb_schema::transcript::Role::Assistant);
    assert!(wire_message(last).contains("part one"), "{last:?}");
}

// A model that only ever pauses ends the turn after a bounded number of
// replies instead of spinning.
#[tokio::test]
async fn pausing_without_end_is_bounded() {
    let mut rig = Rig::new();
    let limit = super::MAX_PAUSES_IN_A_ROW as usize;
    let provider = ScriptedProvider::streams((0..limit + 5).map(|_| paused("more")).collect());
    let setup = rig.setup(provider.clone());

    let outcome = rig.turn(&setup, "go", RunTurnOptions::default()).await;

    assert!(
        matches!(
            &outcome,
            TurnOutcome::Completed {
                stop_reason: rb_providers::StopReason::PauseTurn
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(provider.requests().len(), limit + 1);
}
