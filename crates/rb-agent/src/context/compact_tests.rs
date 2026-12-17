//! Tests for context compaction: the cut point, pruning, the boundary and
//! the history rebuilt from it, and the turn loop's three triggers, driven
//! with the scripted provider.

use super::*;
use crate::context::CompactingPolicy;
use crate::session::store::SessionStore;
use crate::turn::{RunTurnOptions, TurnInput, TurnOutcome, run_turn_with_options};
use rb_providers::testing::{Script, ScriptedProvider, stop, text, tool_call};
use rb_providers::{ProviderError, ProviderErrorKind, ProviderEvent, StopReason};
use rb_testing::TestDir;
use rb_tools::permissions::PermissionEngine;
use std::sync::Arc;
use tokio::sync::Mutex;

// ---- builders ---------------------------------------------------------------

fn user(text: &str) -> TranscriptMessage {
    TranscriptMessage::user_text(text)
}

fn assistant(text: &str) -> TranscriptMessage {
    TranscriptMessage::assistant_text(text)
}

/// An assistant message with signed reasoning, a redacted block, and text.
fn reasoned(text_out: &str) -> TranscriptMessage {
    TranscriptMessage::new(
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                text: format!("thinking behind {text_out}"),
                signature: Some("signed-reasoning".to_string()),
                replay: None,
            },
            ContentBlock::Thinking {
                text: String::new(),
                signature: None,
                replay: Some(ReasoningReplay::AnthropicRedacted {
                    data: "redacted-reasoning".to_string(),
                }),
            },
            ContentBlock::Text {
                text: text_out.to_string(),
            },
        ],
    )
}

fn has_reasoning(messages: &[ProviderMessage]) -> bool {
    messages
        .iter()
        .flat_map(|m| m.content.iter())
        .any(|block| matches!(block, ContentBlock::Thinking { .. }))
}

fn call(id: &str, name: &str, input: serde_json::Value) -> TranscriptMessage {
    TranscriptMessage::new(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: id.to_string(),
            name: name.to_string(),
            input,
            preview: None,
        }],
    )
}

fn result(id: &str, name: &str, output: &str) -> TranscriptMessage {
    TranscriptMessage::new(
        Role::Tool,
        vec![ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            output: output.to_string(),
            is_error: false,
            tool_name: Some(name.to_string()),
            input: None,
            display: None,
            modified_by: Vec::new(),
            cleared_at: None,
            images: Vec::new(),
        }],
    )
}

/// A note message as the delivery point stores it: after the pending tail,
/// before the request goes out.
fn note(text: &str) -> TranscriptMessage {
    TranscriptMessage::new(
        Role::Note,
        vec![ContentBlock::Reminder {
            source: "core".to_string(),
            kind: "job".to_string(),
            key: "core.job".to_string(),
            text: text.to_string(),
            attach: None,
            lifetime: rb_schema::transcript::NoteLifetime::Kept,
            on_compact: rb_schema::transcript::OnCompact::Drop,
            untrusted: false,
        }],
    )
}

fn boundary_of(message: &TranscriptMessage) -> &ContentBlock {
    message
        .content
        .iter()
        .find(|block| matches!(block, ContentBlock::Compaction { .. }))
        .expect("a compaction block")
}

fn message_text(message: &ProviderMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The provider-facing history as comparable text.
fn wire(messages: &[ProviderMessage]) -> String {
    messages
        .iter()
        .map(|m| {
            format!(
                "{:?}:{}",
                m.role,
                serde_json::to_string(&m.content).unwrap()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every tool call before `cut` has its result before `cut`.
fn pairs_intact(messages: &[TranscriptMessage], cut: usize) -> bool {
    let mut open = HashSet::new();
    for message in &messages[..cut] {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse { id, .. } => {
                    open.insert(id.clone());
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    open.remove(tool_use_id);
                }
                _ => {}
            }
        }
    }
    open.is_empty()
}

/// A conversation of `turns` exchanges, each with a file read whose output
/// is `output_chars` long.
fn long_conversation(turns: usize, output_chars: usize) -> Vec<TranscriptMessage> {
    let mut messages = Vec::new();
    for turn in 0..turns {
        let id = format!("call-{turn}");
        messages.push(user(&format!("step {turn}: look at file {turn}")));
        messages.push(call(
            &id,
            "read_file",
            serde_json::json!({ "path": format!("src/file{turn}.rs") }),
        ));
        messages.push(result(&id, "read_file", &"x".repeat(output_chars)));
        messages.push(assistant(&format!("file {turn} looks fine")));
    }
    messages
}

fn settings() -> CompactionSettings {
    CompactionSettings {
        auto: true,
        threshold: 0.85,
        keep_recent_tokens: 60,
        summary_model: None,
        context_window: Some(100_000),
        summary_context_window: None,
        summary_output_limit: OutputLimit::default(),
        limits: Default::default(),
    }
}

fn summary_reply(summary: &str) -> Script {
    Script::Stream(vec![
        text(summary),
        stop(Some(Usage {
            input_tokens: 900,
            output_tokens: 100,
            ..Usage::default()
        })),
    ])
}

/// A summary reply with text in it that still is not a summary: it stopped
/// for `reason` instead of the model finishing on its own.
fn stopped_early(summary: &str, reason: StopReason) -> Script {
    Script::Stream(vec![
        text(summary),
        Ok(ProviderEvent::MessageStop {
            stop_reason: reason,
            usage: None,
        }),
    ])
}

fn reply(text_out: &str, input_tokens: u32) -> Script {
    Script::Stream(vec![
        text(text_out),
        stop(Some(Usage {
            input_tokens,
            output_tokens: 10,
            ..Usage::default()
        })),
    ])
}

fn overflow() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Fatal,
        "anthropic returned HTTP 400: prompt is too long: 230000 tokens > 200000 maximum",
    )
}

struct Harness {
    session: Arc<Mutex<SessionRecord>>,
    store: Arc<SessionStore>,
    engine: Arc<PermissionEngine>,
    dir: TestDir,
}

impl Harness {
    fn new(messages: Vec<TranscriptMessage>, last_context_tokens: u32) -> Self {
        let dir = TestDir::new();
        dir.create_dir(".git");
        let mut session = SessionRecord::new("anthropic", "session-model", "/tmp");
        session.messages = messages;
        session.last_context_tokens = last_context_tokens;
        Self {
            session: Arc::new(Mutex::new(session)),
            store: Arc::new(SessionStore::new(dir.join("sessions"))),
            engine: Arc::new(crate::test_support::regular_engine()),
            dir,
        }
    }

    async fn run_turn(
        &self,
        provider: Arc<ScriptedProvider>,
        compaction: CompactionSettings,
    ) -> (Result<TurnOutcome>, Vec<TurnEvent>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut setup = crate::test_support::turn_setup(
            provider,
            self.engine.clone(),
            self.dir.to_path_buf(),
            "session-model",
        );
        setup.context = Arc::new(CompactingPolicy {
            settings: compaction,
        });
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

    async fn compact(
        &self,
        provider: &ScriptedProvider,
        settings: &CompactionSettings,
        trigger: CompactionTrigger,
        instructions: Option<&str>,
        cancel: Option<&CancellationToken>,
    ) -> (CompactionOutcome, Vec<TurnEvent>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = CompactionContext {
            provider,
            store: self.store.as_ref(),
            sink: &tx.into(),
            cancel,
            session_provider: "p",
            session_model: "session-model",
            config_dir: None,
            project_files: false,
            prompt: None,
            cwd: &self.dir,
            reserve: None,
            pricing: &Default::default(),
        };
        let mut session = self.session.lock().await;
        let outcome = compact(&ctx, settings, &mut session, trigger, instructions)
            .await
            .expect("compaction saves");
        drop(session);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        (outcome, events)
    }

    async fn messages(&self) -> Vec<TranscriptMessage> {
        self.session.lock().await.messages.clone()
    }

    async fn persisted(&self) -> SessionRecord {
        let id = self.session.lock().await.id.clone();
        self.store.load(&id).await.expect("session was saved")
    }
}

// ---- cut point --------------------------------------------------------------

#[test]
fn cut_never_separates_a_tool_call_from_its_result() {
    // 0 user, 1 assistant, 2 user, 3 call, 4 result (large), 5 assistant.
    let messages = vec![
        user("first"),
        assistant("ok"),
        user("read it"),
        call("t1", "read_file", serde_json::json!({ "path": "a.rs" })),
        result("t1", "read_file", &"y".repeat(4_000)),
        assistant("done"),
    ];
    let tail_from = |index: usize| estimate_messages(&messages[index..], &Default::default());

    // A budget that fits the result and the reply but not the call: the cut
    // may not land between them, so it moves past the pair.
    let cut = choose_cut(&messages, 0, tail_from(4)).expect("a cut");
    assert_eq!(cut, 5, "keeps only what follows the pair");
    assert!(pairs_intact(&messages, cut));

    // A budget that fits the call too keeps the pair together.
    let cut = choose_cut(&messages, 0, tail_from(3)).expect("a cut");
    assert_eq!(cut, 3);
    assert!(pairs_intact(&messages, cut));

    // Every cut chosen for any budget keeps pairs intact.
    for budget in [0, 5, 50, 500, 1_000, 2_000, 100_000] {
        if let Some(cut) = choose_cut(&messages, 0, budget) {
            assert!(pairs_intact(&messages, cut), "budget {budget} cut {cut}");
        }
    }
}

#[test]
fn cut_leaves_an_unanswered_call_in_the_kept_part() {
    // The last call waits for approval: its result has not been written.
    let messages = vec![
        user("first"),
        assistant("ok"),
        user("run it"),
        call("t9", "shell", serde_json::json!({ "command": "ls" })),
    ];
    let cut = choose_cut(&messages, 0, 0).expect("a cut");
    assert_eq!(cut, 3, "the open call stays verbatim");
}

#[test]
fn cut_needs_a_reply_to_summarize() {
    assert_eq!(choose_cut(&[user("only a question")], 0, 0), None);
    let messages = vec![user("q"), assistant("a")];
    assert_eq!(
        choose_cut(&messages, 2, 0),
        None,
        "nothing new since the boundary"
    );
    assert_eq!(choose_cut(&messages, 0, 0), Some(2));
}

#[test]
fn cut_keeps_the_most_recent_messages_within_the_budget() {
    let messages = long_conversation(6, 400);
    let budget = estimate_messages(&messages[16..], &Default::default());
    let cut = choose_cut(&messages, 0, budget).expect("a cut");
    assert_eq!(cut, 16, "the earliest cut whose tail fits");
    assert!(estimate_messages(&messages[cut..], &Default::default()) <= budget);
}

/// A user message with an attached file of `chars` characters.
fn user_with_file(text_in: &str, chars: usize) -> TranscriptMessage {
    let content = "let attached = 1;\n".repeat(chars / 18 + 1);
    TranscriptMessage::new(
        Role::User,
        vec![
            ContentBlock::Text {
                text: text_in.to_string(),
            },
            ContentBlock::FileMention {
                path: "src/big.rs".to_string(),
                line_count: content.lines().count(),
                original_bytes: content.len() as u64,
                content,
                truncated: false,
            },
        ],
    )
}

#[test]
fn cut_never_passes_the_unanswered_user_messages() {
    // The new message alone is far over the budget, so the only cut that
    // fits would keep nothing and summarize the request away.
    let mut messages = long_conversation(3, 300);
    messages.push(user_with_file("review the attached file", 100_000));
    let last = messages.len() - 1;
    for budget in [0, 20, 20_000] {
        assert_eq!(
            choose_cut(&messages, 0, budget),
            Some(last),
            "budget {budget}"
        );
    }

    // Every message after the last reply is unanswered and stays.
    messages.insert(last, user("one more thing first"));
    assert_eq!(choose_cut(&messages, 0, 0), Some(last));

    // A display-only notice among them changes nothing.
    messages.insert(last + 1, TranscriptMessage::new(Role::System, Vec::new()));
    assert_eq!(choose_cut(&messages, 0, 0), Some(last));
}

#[test]
fn a_note_after_the_users_words_does_not_hide_them() {
    let mut messages = long_conversation(3, 300);
    messages.push(user_with_file("review the attached file", 100_000));
    let request = messages.len() - 1;
    messages.push(note("It is Monday."));
    assert!(!in_tool_round(&messages));
    for budget in [0, 20, 20_000] {
        assert_eq!(
            choose_cut(&messages, 0, budget),
            Some(request),
            "budget {budget}"
        );
    }
}

#[test]
fn round_results_are_carried_verbatim_up_to_the_cap() {
    let messages = vec![
        user("look at both"),
        TranscriptMessage::new(
            Role::Assistant,
            vec![
                ContentBlock::ToolUse {
                    id: "r1".to_string(),
                    name: "read_file".to_string(),
                    input: serde_json::json!({ "path": "src/a.rs" }),
                    preview: None,
                },
                ContentBlock::ToolUse {
                    id: "r2".to_string(),
                    name: "shell".to_string(),
                    input: serde_json::json!({ "command": "cargo test" }),
                    preview: None,
                },
            ],
        ),
        result("r1", "read_file", &"a".repeat(6_000)),
        result("r2", "shell", &"b".repeat(6_000)),
    ];

    let all =
        latest_round_results(&messages, 20_000, &CompactionLimits::default()).expect("results");
    assert!(all.contains(&"a".repeat(6_000)), "{all}");
    assert!(all.contains(&"b".repeat(6_000)));
    assert!(all.contains("[assistant called read_file] {\"path\":\"src/a.rs\"}"));
    assert!(all.contains("[shell result]"));

    // Past the cap the first output is clipped and the second one, with
    // nothing left, becomes a placeholder.
    let capped =
        latest_round_results(&messages, 4_000, &CompactionLimits::default()).expect("results");
    assert!(
        capped.contains(&format!("{} […]", "a".repeat(4_000))),
        "{capped}"
    );
    assert!(!capped.contains(&"a".repeat(4_001)));
    assert!(capped.contains("[output pruned: 1 lines, 6000 chars]"));
    assert!(!capped.contains("bbbb"));
}

// ---- pruning ----------------------------------------------------------------

#[test]
fn large_tool_outputs_become_a_one_line_placeholder() {
    let big = "line\n".repeat(2_000);
    let rendered = render_for_summary(&result("t1", "shell", &big), &CompactionLimits::default())
        .expect("rendered");
    assert!(
        rendered.contains("[output pruned: 2000 lines, 10000 chars]"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("line\nline"),
        "the output itself is gone"
    );

    let small = render_for_summary(
        &result("t2", "grep", "src/a.rs:3: fn main"),
        &CompactionLimits::default(),
    )
    .unwrap();
    assert!(
        small.contains("src/a.rs:3: fn main"),
        "small output stays: {small}"
    );
}

#[test]
fn reasoning_is_left_out_and_long_arguments_are_clipped() {
    let message = TranscriptMessage::new(
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                text: "secret chain of thought".to_string(),
                signature: Some("sig".to_string()),
                replay: None,
            },
            ContentBlock::Text {
                text: "I will edit the file.".to_string(),
            },
            ContentBlock::ToolUse {
                id: "t1".to_string(),
                name: "write_file".to_string(),
                input: serde_json::json!({ "path": "a.rs", "content": "z".repeat(5_000) }),
                preview: None,
            },
        ],
    );
    let rendered = render_for_summary(&message, &CompactionLimits::default()).expect("rendered");
    assert!(!rendered.contains("secret chain of thought"));
    assert!(rendered.contains("I will edit the file."));
    assert!(rendered.contains("[assistant called write_file]"));
    assert!(
        rendered.len() < 2_000,
        "arguments clipped: {}",
        rendered.len()
    );
}

#[test]
fn touched_files_split_reads_from_changes() {
    let messages = vec![
        call("1", "read_file", serde_json::json!({ "path": "a.rs" })),
        call("2", "edit_file", serde_json::json!({ "path": "b.rs" })),
        call("3", "write_file", serde_json::json!({ "path": "c.rs" })),
        call("4", "shell", serde_json::json!({ "command": "ls" })),
    ];
    let (read, modified) = touched_files(&messages);
    assert_eq!(read, vec!["a.rs"]);
    assert_eq!(modified, vec!["b.rs", "c.rs"]);
    assert_eq!(
        merge_paths(&["x.rs".to_string(), "b.rs".to_string()], modified),
        vec!["x.rs", "b.rs", "c.rs"]
    );
}

// ---- boundary and provider-facing history -----------------------------------

fn marker(first_kept_id: Option<String>) -> TranscriptMessage {
    TranscriptMessage::new(
        Role::System,
        vec![ContentBlock::Compaction {
            summary: "## Goal\nship it".to_string(),
            trigger: CompactionTrigger::Manual,
            first_kept_id,
            tokens_before: 1_000,
            tokens_after: 100,
            summarized_messages: 2,
            files_read: vec!["a.rs".to_string()],
            files_modified: vec!["b.rs".to_string()],
            model: "m".to_string(),
            preserve: Default::default(),
        }],
    )
}

#[test]
fn history_starts_with_the_summary_then_the_kept_messages() {
    let u1 = user("old question");
    let a1 = TranscriptMessage::new(
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                text: "old reasoning".to_string(),
                signature: Some("sig".to_string()),
                replay: None,
            },
            ContentBlock::Text {
                text: "old answer".to_string(),
            },
        ],
    );
    let u2 = user("recent question");
    let a2 = assistant("recent answer");
    let first_kept = Some(u2.id.clone());
    let mut messages = vec![u1, a1, u2, a2, marker(first_kept)];
    messages.push(user("after the compaction"));

    let history = provider_messages(&messages);
    assert_eq!(history.len(), 4);
    assert!(matches!(history[0].role, Role::User));
    let summary = message_text(&history[0]);
    assert!(
        summary.contains("<summary>\n## Goal\nship it\n</summary>"),
        "{summary}"
    );
    assert!(summary.contains("Files modified earlier: b.rs"));
    assert!(summary.contains("Files read earlier: a.rs"));
    assert_eq!(message_text(&history[1]), "recent question");
    assert_eq!(message_text(&history[2]), "recent answer");
    assert_eq!(message_text(&history[3]), "after the compaction");
    let all = wire(&history);
    assert!(
        !all.contains("old reasoning"),
        "reasoning before the boundary is gone"
    );
    assert!(!all.contains("old answer"));
}

#[test]
fn kept_messages_go_out_without_reasoning_and_later_ones_keep_it() {
    let u1 = user("old question");
    let a1 = reasoned("old answer");
    let u2 = user("recent question");
    let a2 = reasoned("recent answer");
    let first_kept = Some(u2.id.clone());
    // A tool call with reasoning in the kept part keeps the call itself.
    let call_with_reasoning = TranscriptMessage::new(
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                text: "why read".to_string(),
                signature: Some("sig".to_string()),
                replay: None,
            },
            ContentBlock::ToolUse {
                id: "c1".to_string(),
                name: "read_file".to_string(),
                input: serde_json::json!({ "path": "a.rs" }),
                preview: None,
            },
        ],
    );
    // Reasoning alone leaves nothing to send.
    let only_reasoning = TranscriptMessage::new(
        Role::Assistant,
        vec![ContentBlock::Thinking {
            text: "cut off".to_string(),
            signature: Some("sig".to_string()),
            replay: None,
        }],
    );
    let mut messages = vec![
        u1,
        a1,
        u2,
        a2,
        call_with_reasoning,
        result("c1", "read_file", "contents"),
        only_reasoning,
        marker(first_kept),
    ];
    // Produced after the compaction, with the summary in front: unchanged.
    messages.push(user("after"));
    messages.push(reasoned("fresh answer"));

    let history = provider_messages(&messages);
    let kept: Vec<_> = history[..history.len() - 1].to_vec();
    assert!(!has_reasoning(&kept), "{}", wire(&kept));
    assert!(!wire(&kept).contains("signed-reasoning"));
    assert!(!wire(&kept).contains("redacted-reasoning"));
    assert_eq!(message_text(&history[2]), "recent answer");
    assert!(
        history.iter().any(|m| m.content.iter().any(|b| matches!(
            b,
            ContentBlock::ToolUse { id, .. } if id == "c1"
        ))),
        "the tool call stays"
    );
    // summary, u2, a2, call, result, after, fresh answer: the reasoning-only
    // message is gone.
    assert_eq!(history.len(), 7, "{}", wire(&history));
    let fresh = history.last().unwrap();
    assert!(
        fresh.content.iter().any(|b| matches!(
            b,
            ContentBlock::Thinking { signature: Some(sig), .. } if sig == "signed-reasoning"
        )),
        "a reply made behind the summary keeps its reasoning"
    );
    assert!(fresh.content.iter().any(|b| matches!(
        b,
        ContentBlock::Thinking {
            replay: Some(ReasoningReplay::AnthropicRedacted { .. }),
            ..
        }
    )));

    // The stored transcript is untouched and a reload rebuilds the same list.
    let reloaded: Vec<TranscriptMessage> =
        serde_json::from_str(&serde_json::to_string(&messages).unwrap()).unwrap();
    assert_eq!(wire(&provider_messages(&reloaded)), wire(&history));
    assert!(matches!(
        messages[1].content[0],
        ContentBlock::Thinking { .. }
    ));
}

#[test]
fn a_boundary_that_kept_nothing_is_followed_by_later_messages_only() {
    let messages = vec![user("q"), assistant("a"), marker(None), user("next")];
    let history = provider_messages(&messages);
    assert_eq!(history.len(), 2);
    assert_eq!(message_text(&history[1]), "next");
}

#[test]
fn without_a_boundary_the_history_is_the_transcript_without_notices() {
    let messages = vec![
        user("q"),
        TranscriptMessage::system_text("a notice"),
        assistant("a"),
    ];
    let history = provider_messages(&messages);
    assert_eq!(history.len(), 2);
    assert!(!wire(&history).contains("a notice"));
}

// ---- threshold --------------------------------------------------------------

#[test]
fn threshold_compares_the_estimate_with_the_usable_window() {
    let mut session = SessionRecord::new("p", "m", "/tmp");
    session.messages = vec![user("q"), assistant("a")];
    let settings = settings();
    // 100k window, 20k reserved: 80k usable, 85 percent is 68k.
    assert_eq!(settings.usable_window(None), Some(80_000));
    session.last_context_tokens = 60_000;
    assert!(!settings.should_compact(&session, None));
    session.last_context_tokens = 69_000;
    assert!(settings.should_compact(&session, None));

    // Messages added since the last response count too.
    session.last_context_tokens = 66_000;
    session
        .messages
        .push(result("t", "shell", &"o".repeat(12_000)));
    assert!(settings.should_compact(&session, None));

    // A large output limit reserves at most a quarter of the window.
    assert_eq!(settings.usable_window(Some(64_000)), Some(75_000));

    let off = CompactionSettings {
        auto: false,
        ..settings.clone()
    };
    assert!(!off.should_compact(&session, None));
    let unknown_window = CompactionSettings {
        context_window: None,
        ..settings
    };
    assert!(!unknown_window.should_compact(&session, None));
}

// ---- compaction itself ------------------------------------------------------

#[tokio::test]
async fn compaction_records_a_boundary_that_survives_a_reload() {
    let harness = Harness::new(long_conversation(5, 6_000), 40_000);
    let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nreview the files")]);
    let (outcome, events) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            None,
            None,
        )
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);

    // The summary request: the compaction prompt, no tools, the old
    // conversation as text with the big outputs pruned.
    let request = &provider.requests()[0];
    assert!(request.tools.is_empty());
    assert!(request.system[0].text.contains("## Pending"));
    assert_eq!(request.reasoning_effort, ReasoningEffort::Low);
    let input = message_text(&request.messages[0]);
    assert!(input.contains("<conversation>"), "{input}");
    assert!(input.contains("step 0: look at file 0"));
    assert!(
        input.contains("[output pruned: 1 lines, 6000 chars]"),
        "{input}"
    );
    assert!(!input.contains(&"x".repeat(100)), "outputs are pruned");
    assert!(input.contains("<files-read>\nsrc/file0.rs"), "{input}");

    let messages = harness.messages().await;
    let last = messages.last().unwrap();
    assert!(matches!(last.role, Role::System));
    let ContentBlock::Compaction {
        summary,
        trigger,
        first_kept_id,
        tokens_before,
        tokens_after,
        summarized_messages,
        model,
        ..
    } = boundary_of(last)
    else {
        unreachable!()
    };
    assert_eq!(summary, "## Goal\nreview the files");
    assert_eq!(*trigger, CompactionTrigger::Manual);
    assert_eq!(model, "session-model");
    let first_kept = first_kept_id.clone().expect("recent messages kept");
    let kept_index = messages.iter().position(|m| m.id == first_kept).unwrap();
    assert!(pairs_intact(&messages, kept_index));
    assert_eq!(*summarized_messages, kept_index);
    assert!(tokens_after < tokens_before);

    // The full history stays on disk, and a reload rebuilds the same request.
    let persisted = harness.persisted().await;
    assert_eq!(persisted.messages.len(), 21, "20 messages and the boundary");
    assert_eq!(
        wire(&provider_messages(&persisted.messages)),
        wire(&provider_messages(&messages))
    );
    assert_eq!(persisted.last_context_tokens, *tokens_after);
    assert_eq!(
        persisted.usage_total.output_tokens, 100,
        "the summary is billed"
    );
    let [booked] = persisted.model_usage.as_slice() else {
        panic!("{:?}", persisted.model_usage);
    };
    assert_eq!(
        (booked.provider.as_str(), booked.model.as_str()),
        ("p", "session-model"),
        "the summary counts as the session's model"
    );
    assert_eq!(booked.usage.output_tokens, 100);

    assert!(matches!(
        events.first(),
        Some(TurnEvent::CompactionStarted {
            trigger: CompactionTrigger::Manual
        })
    ));
    assert!(events.iter().any(|e| matches!(
        e,
        TurnEvent::CompactionFinished { last_context_tokens, .. } if last_context_tokens == tokens_after
    )));
}

fn picture(name: &str) -> rb_schema::transcript::ImageRef {
    rb_schema::transcript::ImageRef {
        hash: "f".repeat(64),
        media_type: "image/png".into(),
        bytes: 4096,
        width: 800,
        height: 600,
        name: Some(name.to_string()),
        original: None,
    }
}

// The summarizer is told which pictures the old part held, by name, and is
// never sent one: the summary request has no image block and no bytes.
#[tokio::test]
async fn compaction_lists_images_by_name_and_never_sends_them() {
    let mut messages = vec![
        TranscriptMessage::new(
            Role::User,
            vec![
                ContentBlock::Image(picture("Image #1")),
                ContentBlock::Text {
                    text: "what is wrong in [Image #1]?".into(),
                },
            ],
        ),
        assistant("the button is misaligned"),
        call("p1", "read_file", serde_json::json!({"path": "logo.png"})),
    ];
    let mut shot = result("p1", "read_file", "[image file logo.png: png 4 KB]");
    if let ContentBlock::ToolResult { images, .. } = &mut shot.content[0] {
        images.push(picture("logo.png"));
    }
    messages.push(shot);
    messages.extend(long_conversation(5, 6_000));
    let harness = Harness::new(messages, 40_000);
    let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nfix the button")]);
    let (outcome, _) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            None,
            None,
        )
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);

    let request = &provider.requests()[0];
    assert!(
        request
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .all(|block| !matches!(block, ContentBlock::Image(_))),
        "no image block goes to the summarizer"
    );
    let input = message_text(&request.messages[0]);
    assert!(
        input.contains("[user attached image Image #1 (800x600 png, 4 KB)]"),
        "{input}"
    );
    assert!(
        input.contains("[image: logo.png (800x600 png, 4 KB)]"),
        "{input}"
    );
    assert!(
        input.contains(
            "<images>\nImage #1 (800x600 png, 4 KB)\nlogo.png (800x600 png, 4 KB)\n</images>"
        ),
        "{input}"
    );
    assert!(!input.contains(&"f".repeat(64)), "no hash either");

    // After the boundary the pictures are gone from the request: the summary
    // stands in for them.
    let history = provider_messages(&harness.messages().await);
    assert!(
        history
            .iter()
            .flat_map(|m| m.content.iter())
            .all(|block| !matches!(block, ContentBlock::Image(_)))
    );
}

#[test]
fn the_context_estimate_counts_what_a_picture_costs() {
    let plain = vec![user("look")];
    let with_image = vec![TranscriptMessage::new(
        Role::User,
        vec![
            ContentBlock::Image(picture("Image #1")),
            ContentBlock::Text {
                text: "look".into(),
            },
        ],
    )];
    let cleared = Cleared::new();
    let chars = |messages: &[TranscriptMessage]| -> usize {
        messages
            .iter()
            .flat_map(|m| m.content.iter())
            .map(|block| block_chars(block, &cleared))
            .sum()
    };
    // 800 x 600 is 640 tokens at width * height / 750.
    assert_eq!(chars(&with_image) - chars(&plain), 640 * 4);
}

#[tokio::test]
async fn context_figure_after_compaction_drops_the_summarized_part() {
    let messages = long_conversation(5, 6_000);
    let region_tokens = estimate_messages(&messages[..16], &Default::default());
    let harness = Harness::new(messages, 40_000);
    let before = context_estimate(&*harness.session.lock().await);
    let provider = ScriptedProvider::new(vec![summary_reply("short summary")]);
    let (outcome, _) = harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);

    let session = harness.session.lock().await;
    let after = session.last_context_tokens;
    assert!(after < before, "{after} < {before}");
    assert!(
        after <= before - region_tokens / 2,
        "most of the summarized part is gone: {before} -> {after}"
    );
    // The boundary is the last message, so the estimate is the figure.
    assert_eq!(context_estimate(&session), after);
}

#[tokio::test]
async fn a_second_compaction_carries_the_first_summary_forward() {
    let harness = Harness::new(long_conversation(5, 100), 10_000);
    let provider = ScriptedProvider::new(vec![
        summary_reply("first summary"),
        summary_reply("second summary"),
    ]);
    let small = CompactionSettings {
        keep_recent_tokens: 10,
        ..settings()
    };
    harness
        .compact(&provider, &small, CompactionTrigger::Auto, None, None)
        .await;
    {
        let mut session = harness.session.lock().await;
        session.messages.extend(long_conversation(2, 100));
    }
    let (outcome, _) = harness
        .compact(&provider, &small, CompactionTrigger::Auto, None, None)
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);
    let input = message_text(&provider.requests()[1].messages[0]);
    assert!(
        input.contains("<previous-summary>\nfirst summary\n</previous-summary>"),
        "{input}"
    );
    // File lists accumulate: file 4 was read only before the first boundary.
    let files_read = input
        .split("<files-read>")
        .nth(1)
        .and_then(|rest| rest.split("</files-read>").next())
        .expect("a files-read section");
    assert!(files_read.contains("src/file4.rs"), "{files_read}");
    let history = provider_messages(&harness.messages().await);
    assert!(message_text(&history[0]).contains("second summary"));
    assert!(!wire(&history).contains("first summary"));
}

#[tokio::test]
async fn manual_compaction_passes_the_user_instructions() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let provider = ScriptedProvider::new(vec![summary_reply("s")]);
    let (outcome, _) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            Some("  keep the API notes "),
            None,
        )
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);
    let input = message_text(&provider.requests()[0].messages[0]);
    assert!(input.contains("<instructions>\nkeep the API notes\n</instructions>"));
}

#[tokio::test]
async fn nothing_to_compact_sends_nothing() {
    let harness = Harness::new(vec![user("hello")], 0);
    let provider = ScriptedProvider::new(vec![summary_reply("s")]);
    let (outcome, events) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            None,
            None,
        )
        .await;
    assert_eq!(outcome, CompactionOutcome::NothingToCompact);
    assert_eq!(provider.calls(), 0);
    assert!(events.is_empty());
}

#[tokio::test]
async fn a_failing_summary_model_falls_back_to_the_session_model() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let provider = ScriptedProvider::new(vec![
        Script::SendFails(ProviderError::new(
            ProviderErrorKind::Fatal,
            "model cheap-model not found",
        )),
        summary_reply("s"),
    ]);
    let settings = CompactionSettings {
        summary_model: Some("cheap-model".to_string()),
        ..settings()
    };
    let (outcome, _) = harness
        .compact(&provider, &settings, CompactionTrigger::Manual, None, None)
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);
    let requests = provider.requests();
    assert_eq!(requests[0].model, "cheap-model");
    assert_eq!(requests[1].model, "session-model");
    let messages = harness.messages().await;
    let ContentBlock::Compaction { model, .. } = boundary_of(messages.last().unwrap()) else {
        unreachable!()
    };
    assert_eq!(model, "session-model");
}

#[tokio::test]
async fn a_failed_compaction_leaves_the_session_unchanged() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let before = harness.messages().await.len();
    let provider = ScriptedProvider::new(vec![Script::SendFails(ProviderError::new(
        ProviderErrorKind::Fatal,
        "invalid api key",
    ))]);
    let (outcome, events) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            None,
            None,
        )
        .await;
    assert!(matches!(outcome, CompactionOutcome::Failed(ref e) if e.contains("invalid api key")));
    assert_eq!(harness.messages().await.len(), before);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TurnEvent::CompactionFailed { .. }))
    );
}

#[tokio::test]
async fn cancel_stops_the_summary_request() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let before = harness.messages().await.len();
    let provider = ScriptedProvider::new(vec![Script::Hang]);
    let token = CancellationToken::new();
    let cancel = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        cancel.cancel();
    });
    let (outcome, events) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            None,
            Some(&token),
        )
        .await;
    assert_eq!(outcome, CompactionOutcome::Cancelled);
    assert_eq!(harness.messages().await.len(), before);
    assert!(events.iter().any(|e| matches!(
        e,
        TurnEvent::CompactionFailed { error, .. } if error == "cancelled"
    )));
}

#[tokio::test]
async fn a_summary_cut_by_the_output_limit_never_opens_a_boundary() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let before = harness.messages().await.len();
    let provider = ScriptedProvider::new(vec![stopped_early(
        "half a summary that the output limit cut",
        StopReason::MaxTokens,
    )]);
    let (outcome, events) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            None,
            None,
        )
        .await;
    assert!(matches!(
        outcome,
        CompactionOutcome::Failed(ref e) if e.contains("stopped early (max_tokens)")
    ));
    // The truncated text never became a boundary, however much of it
    // arrived, and the recovery the retry seam allows stayed bounded.
    assert_eq!(provider.calls(), 3);
    let messages = harness.messages().await;
    assert_eq!(messages.len(), before);
    assert!(latest_boundary(&messages).is_none());
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TurnEvent::CompactionFailed { .. }))
    );
}

#[tokio::test]
async fn a_summary_that_stops_for_another_reason_never_opens_a_boundary() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let before = harness.messages().await.len();
    let provider = ScriptedProvider::new(vec![stopped_early(
        "a refusal is not a summary",
        StopReason::Other("refusal".to_string()),
    )]);
    let (outcome, _) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            None,
            None,
        )
        .await;
    assert!(matches!(
        outcome,
        CompactionOutcome::Failed(ref e) if e.contains("stopped early (refusal)")
    ));
    let messages = harness.messages().await;
    assert_eq!(messages.len(), before);
    assert!(latest_boundary(&messages).is_none());
}

#[tokio::test]
async fn a_summary_stream_that_ends_without_a_stop_is_retried_whole() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    // The first reply is text and then the stream simply ends: no stop at
    // all, so nothing says the summary is whole.
    let provider = ScriptedProvider::new(vec![
        Script::Stream(vec![text("cut off mid-sentence")]),
        summary_reply("the whole summary"),
    ]);
    let (outcome, _) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            None,
            None,
        )
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);
    assert_eq!(provider.calls(), 2, "one bounded retry, then a whole reply");
    let messages = harness.messages().await;
    let ContentBlock::Compaction { summary, .. } = boundary_of(messages.last().unwrap()) else {
        unreachable!()
    };
    assert_eq!(summary, "the whole summary");
}

#[tokio::test]
async fn a_failed_summary_preserves_the_session_and_its_reload() {
    let messages = long_conversation(3, 100);
    let history_before = provider_messages(&messages);
    let harness = Harness::new(messages, 1_000);
    {
        let session = harness.session.lock().await;
        harness.store.save(&session).await.expect("saved");
    }
    let provider =
        ScriptedProvider::new(vec![stopped_early("half a summary", StopReason::MaxTokens)]);
    let (outcome, _) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            None,
            None,
        )
        .await;
    assert!(matches!(outcome, CompactionOutcome::Failed(_)));
    // Nothing was summarized away: the store still holds the whole history,
    // and a reload rebuilds the same request as before the attempt.
    let persisted = harness.persisted().await;
    assert!(latest_boundary(&persisted.messages).is_none());
    assert_eq!(
        wire(&provider_messages(&persisted.messages)),
        wire(&history_before)
    );
}

#[tokio::test]
async fn compaction_between_turns_keeps_recent_turns_without_their_reasoning() {
    let mut messages = vec![user("step 0"), reasoned("answer 0")];
    for turn in 1..5 {
        messages.push(user(&format!("step {turn}")));
        messages.push(reasoned(&format!("answer {turn}")));
    }
    let harness = Harness::new(messages, 4_000);
    let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nthe steps")]);
    let (outcome, _) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Manual,
            None,
            None,
        )
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);

    let stored = harness.messages().await;
    let ContentBlock::Compaction { first_kept_id, .. } = boundary_of(stored.last().unwrap()) else {
        unreachable!()
    };
    assert!(first_kept_id.is_some(), "recent turns were kept");
    let history = provider_messages(&stored);
    assert!(history.len() > 1);
    assert!(!has_reasoning(&history), "{}", wire(&history));
    // Reasoning stays in the stored transcript.
    assert!(has_reasoning(
        &stored
            .iter()
            .map(|m| ProviderMessage {
                role: m.role,
                content: m.content.clone()
            })
            .collect::<Vec<_>>()
    ));
    let persisted = harness.persisted().await;
    assert_eq!(
        wire(&provider_messages(&persisted.messages)),
        wire(&history)
    );
}

#[tokio::test]
async fn compaction_inside_a_tool_round_keeps_nothing_and_carries_the_request() {
    let round_call = TranscriptMessage::new(
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                text: "need the file".to_string(),
                signature: Some("signed-reasoning".to_string()),
                replay: None,
            },
            ContentBlock::ToolUse {
                id: "c9".to_string(),
                name: "read_file".to_string(),
                input: serde_json::json!({ "path": "src/main.rs" }),
                preview: None,
            },
        ],
    );
    let mut messages = long_conversation(3, 300);
    messages.push(user("now refactor main.rs, keeping the public API"));
    messages.push(round_call);
    messages.push(result("c9", "read_file", "fn main() {}"));
    let harness = Harness::new(messages, 4_000);
    let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nrefactor")]);
    let (outcome, _) = harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);

    let stored = harness.messages().await;
    let ContentBlock::Compaction {
        summary,
        first_kept_id,
        ..
    } = boundary_of(stored.last().unwrap())
    else {
        unreachable!()
    };
    assert!(first_kept_id.is_none(), "the open round is summarized too");
    assert!(summary.starts_with("## Goal\nrefactor"));
    assert!(
        summary.contains("now refactor main.rs, keeping the public API"),
        "{summary}"
    );
    let history = provider_messages(&stored);
    assert_eq!(history.len(), 1, "{}", wire(&history));
    assert!(matches!(history[0].role, Role::User));
    assert!(!has_reasoning(&history));
}

#[tokio::test]
async fn a_note_after_the_tool_batch_does_not_end_the_round() {
    // The delivery point stores its note before the request goes out, so an
    // overflow of that request finds the note at the tail.
    let round_call = TranscriptMessage::new(
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                text: "need the file".to_string(),
                signature: Some("signed-reasoning".to_string()),
                replay: None,
            },
            ContentBlock::ToolUse {
                id: "c9".to_string(),
                name: "read_file".to_string(),
                input: serde_json::json!({ "path": "src/main.rs" }),
                preview: None,
            },
        ],
    );
    let mut messages = long_conversation(3, 300);
    messages.push(user("now refactor main.rs, keeping the public API"));
    messages.push(round_call);
    messages.push(result("c9", "read_file", "fn main() {}"));
    messages.push(note("The build finished."));
    let harness = Harness::new(messages, 4_000);
    let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nrefactor")]);
    let (outcome, _) = harness
        .compact(
            &provider,
            &settings(),
            CompactionTrigger::Overflow,
            None,
            None,
        )
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);

    let stored = harness.messages().await;
    let ContentBlock::Compaction {
        summary,
        first_kept_id,
        ..
    } = boundary_of(stored.last().unwrap())
    else {
        unreachable!()
    };
    assert!(first_kept_id.is_none(), "the open round is summarized too");
    assert!(
        summary.contains("now refactor main.rs, keeping the public API"),
        "{summary}"
    );
    assert!(
        summary.contains("## Results of the latest tool calls, verbatim"),
        "{summary}"
    );
    assert!(summary.contains("fn main() {}"), "{summary}");
    let history = provider_messages(&stored);
    assert!(!has_reasoning(&history), "{}", wire(&history));
    assert!(
        history.iter().all(|m| !m
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }))),
        "the call does not go back without its reasoning: {}",
        wire(&history)
    );
}

#[tokio::test]
async fn auto_compaction_keeps_a_new_user_message_larger_than_the_budget() {
    let mut messages = long_conversation(4, 500);
    let file_message = user_with_file("review the attached file", 100_000);
    let file_id = file_message.id.clone();
    messages.push(file_message);
    let harness = Harness::new(messages, 70_000);
    let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nreview")]);
    let (outcome, _) = harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);

    let stored = harness.messages().await;
    let ContentBlock::Compaction { first_kept_id, .. } = boundary_of(stored.last().unwrap()) else {
        unreachable!()
    };
    assert_eq!(first_kept_id.as_deref(), Some(file_id.as_str()));
    let history = provider_messages(&stored);
    assert_eq!(history.len(), 2, "{}", wire(&history));
    let ContentBlock::FileMention { content, .. } = &history[1].content[1] else {
        panic!("the attachment goes out: {}", wire(&history));
    };
    assert!(content.len() > 100_000, "the attachment is whole");
}

#[tokio::test]
async fn compaction_inside_a_tool_round_carries_the_fresh_results_verbatim() {
    let output: String = (0..1_000)
        .map(|n| format!("line {n} of main.rs\n"))
        .collect();
    assert!(output.len() > PRUNE_OUTPUT_CHARS * 4);
    let mut messages = long_conversation(3, 300);
    messages.push(user("now refactor main.rs"));
    messages.push(call(
        "c9",
        "read_file",
        serde_json::json!({ "path": "src/main.rs" }),
    ));
    messages.push(result("c9", "read_file", &output));
    let harness = Harness::new(messages, 70_000);
    let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nrefactor")]);
    let keep_more = CompactionSettings {
        keep_recent_tokens: 20_000,
        ..settings()
    };
    let (outcome, _) = harness
        .compact(&provider, &keep_more, CompactionTrigger::Auto, None, None)
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);

    let stored = harness.messages().await;
    let history = provider_messages(&stored);
    assert_eq!(history.len(), 1, "{}", wire(&history));
    let sent = message_text(&history[0]);
    assert!(sent.contains(&output), "the fresh read survives: {sent}");
    assert!(sent.contains("[assistant called read_file] {\"path\":\"src/main.rs\"}"));
}

// ---- the turn loop ----------------------------------------------------------

#[tokio::test]
async fn a_failing_auto_compaction_is_not_retried_in_front_of_every_request() {
    let mut messages = long_conversation(5, 2_000);
    messages.push(user("now look at file 4"));
    let harness = Harness::new(messages, 70_000);
    let mut round = tool_call("t1", "no_such_tool", "{}");
    round.push(stop(Some(Usage {
        input_tokens: 75_000,
        output_tokens: 10,
        ..Usage::default()
    })));
    let provider = ScriptedProvider::new(vec![
        // The summary comes back empty: a failed compaction.
        Script::Stream(vec![stop(None)]),
        Script::Stream(round),
        reply("done", 76_000),
    ]);
    let (result, events) = harness.run_turn(provider.clone(), settings()).await;
    result.expect("turn");

    // One failed summary, then both requests of the turn. Still over the
    // threshold on the second request, and no second summary attempt.
    assert_eq!(provider.calls(), 3);
    let started = events
        .iter()
        .filter(|e| matches!(e, TurnEvent::CompactionStarted { .. }))
        .count();
    assert_eq!(started, 1);
}

#[tokio::test]
async fn the_loop_compacts_inside_a_tool_round_without_replaying_reasoning() {
    let mut messages = long_conversation(5, 2_000);
    messages.push(user("now look at file 4"));
    messages.push(TranscriptMessage::new(
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                text: "let me look".to_string(),
                signature: Some("signed-reasoning".to_string()),
                replay: None,
            },
            ContentBlock::ToolUse {
                id: "c-open".to_string(),
                name: "read_file".to_string(),
                input: serde_json::json!({ "path": "src/file4.rs" }),
                preview: None,
            },
        ],
    ));
    messages.push(result("c-open", "read_file", "contents of file 4"));
    let harness = Harness::new(messages, 70_000);
    let provider = ScriptedProvider::new(vec![
        summary_reply("## Goal\nlook at file 4"),
        reply("looks fine", 3_000),
    ]);
    let (result, _) = harness.run_turn(provider.clone(), settings()).await;
    result.expect("turn");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let turn_request = &requests[1];
    assert!(
        !has_reasoning(&turn_request.messages),
        "{}",
        wire(&turn_request.messages)
    );
    assert!(!wire(&turn_request.messages).contains("c-open"));
    assert!(message_text(&turn_request.messages[0]).contains("now look at file 4"));
}

#[tokio::test]
async fn the_loop_compacts_before_a_request_near_the_window() {
    let mut messages = long_conversation(5, 2_000);
    messages.push(user("now fix file 4"));
    // 70k of an 80k usable window is past the 85 percent threshold.
    let harness = Harness::new(messages, 70_000);
    let provider = ScriptedProvider::new(vec![
        summary_reply("## Goal\nfix the files"),
        reply("fixed", 5_000),
    ]);
    let (result, events) = harness.run_turn(provider.clone(), settings()).await;
    result.expect("turn");

    let requests = provider.requests();
    assert_eq!(
        requests.len(),
        2,
        "a summary request, then the turn's request"
    );
    assert!(requests[0].tools.is_empty());
    let turn_request = &requests[1];
    assert!(message_text(&turn_request.messages[0]).contains("fix the files"));
    assert_eq!(
        message_text(turn_request.messages.last().unwrap()),
        "now fix file 4",
        "the new user message goes out verbatim"
    );
    assert!(turn_request.messages.len() < 10);

    let started = events
        .iter()
        .position(|e| {
            matches!(
                e,
                TurnEvent::CompactionStarted {
                    trigger: CompactionTrigger::Auto
                }
            )
        })
        .expect("compaction started");
    let finished = events
        .iter()
        .position(|e| matches!(e, TurnEvent::CompactionFinished { .. }))
        .expect("compaction finished");
    let reply_start = events
        .iter()
        .position(|e| matches!(e, TurnEvent::AssistantTextDelta { .. }))
        .expect("the reply streamed");
    assert!(started < finished && finished < reply_start);

    // The reported usage replaces the estimate once the reply is in.
    let persisted = harness.persisted().await;
    assert_eq!(persisted.last_context_tokens, 5_010);
    // Reloading rebuilds exactly the history that was sent.
    let sent_through = persisted.messages.len() - 1;
    assert_eq!(
        wire(&provider_messages(&persisted.messages[..sent_through])),
        wire(&turn_request.messages)
    );
}

#[tokio::test]
async fn the_loop_leaves_a_small_context_alone() {
    let mut messages = long_conversation(2, 100);
    messages.push(user("next"));
    let harness = Harness::new(messages, 3_000);
    let provider = ScriptedProvider::new(vec![reply("ok", 3_100)]);
    let (result, events) = harness.run_turn(provider.clone(), settings()).await;
    result.expect("turn");
    assert_eq!(provider.calls(), 1);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, TurnEvent::CompactionStarted { .. }))
    );
}

#[tokio::test]
async fn a_context_overflow_is_compacted_and_retried_once() {
    let mut messages = long_conversation(4, 500);
    messages.push(user("continue"));
    // The window is unknown, so only the provider's refusal can trigger it.
    let harness = Harness::new(messages, 0);
    let provider = ScriptedProvider::new(vec![
        Script::SendFails(overflow()),
        summary_reply("summary"),
        reply("done", 2_000),
    ]);
    let unknown_window = CompactionSettings {
        context_window: None,
        ..settings()
    };
    let (result, events) = harness.run_turn(provider.clone(), unknown_window).await;
    result.expect("the retry succeeds");
    assert_eq!(provider.calls(), 3);
    assert!(events.iter().any(|e| matches!(
        e,
        TurnEvent::CompactionFinished {
            trigger: CompactionTrigger::Overflow,
            ..
        }
    )));
    let retried = &provider.requests()[2];
    assert!(message_text(&retried.messages[0]).contains("<summary>"));
}

#[tokio::test]
async fn an_overflow_reported_in_the_stream_is_retried_too() {
    let mut messages = long_conversation(4, 500);
    messages.push(user("continue"));
    let harness = Harness::new(messages, 0);
    let provider = ScriptedProvider::new(vec![
        Script::Stream(vec![Err(ProviderError::from_stream_error(
            Some("context_length_exceeded"),
            "Your input exceeds the context window of this model.".to_string(),
        ))]),
        summary_reply("summary"),
        reply("done", 2_000),
    ]);
    let (result, _) = harness.run_turn(provider.clone(), settings()).await;
    result.expect("the retry succeeds");
    assert_eq!(provider.calls(), 3);
}

#[tokio::test]
async fn a_second_overflow_is_reported_not_compacted_again() {
    let mut messages = long_conversation(4, 500);
    messages.push(user("continue"));
    let harness = Harness::new(messages, 0);
    let provider = ScriptedProvider::new(vec![
        Script::SendFails(overflow()),
        summary_reply("summary"),
        Script::SendFails(overflow()),
    ]);
    let (result, events) = harness.run_turn(provider.clone(), settings()).await;
    let err = result.expect_err("the second refusal stands");
    assert!(is_context_overflow(&err));
    assert_eq!(provider.calls(), 3, "one compaction, one retry");
    let finished = events
        .iter()
        .filter(|e| matches!(e, TurnEvent::CompactionFinished { .. }))
        .count();
    assert_eq!(finished, 1);
}

#[tokio::test]
async fn overflow_recovery_is_off_when_compaction_is_disabled() {
    let mut messages = long_conversation(4, 500);
    messages.push(user("continue"));
    let harness = Harness::new(messages, 0);
    let provider = ScriptedProvider::new(vec![Script::SendFails(overflow())]);
    let disabled = CompactionSettings {
        auto: false,
        ..settings()
    };
    let (result, _) = harness.run_turn(provider.clone(), disabled).await;
    assert!(result.is_err());
    assert_eq!(provider.calls(), 1);
}

// ---- hooks -----------------------------------------------------------------

/// A hook that answers `compact.before` with one directive and records the
/// contexts it saw.
struct CompactHook {
    reply: rb_schema::hook::CompactReply,
    seen: std::sync::Mutex<Vec<rb_schema::hook::CompactCtx>>,
    after: std::sync::Mutex<Vec<rb_schema::hook::CompactAfterCtx>>,
}

impl CompactHook {
    fn new(directive: rb_schema::hook::CompactDirective) -> Arc<Self> {
        Self::replying(rb_schema::hook::CompactReply::of(directive))
    }

    fn replying(reply: rb_schema::hook::CompactReply) -> Arc<Self> {
        Arc::new(Self {
            reply,
            seen: std::sync::Mutex::default(),
            after: std::sync::Mutex::default(),
        })
    }
}

#[async_trait::async_trait]
impl crate::hooks::Hooks for CompactHook {
    async fn compact_before(
        &self,
        ctx: &rb_schema::hook::CompactCtx,
    ) -> rb_schema::hook::CompactReply {
        self.seen.lock().unwrap().push(ctx.clone());
        self.reply.clone()
    }

    async fn compact_after(&self, ctx: &rb_schema::hook::CompactAfterCtx) {
        self.after.lock().unwrap().push(ctx.clone());
    }
}

impl Harness {
    /// [`Harness::compact`] with `hooks` on the sink.
    async fn compact_hooked(
        &self,
        provider: &ScriptedProvider,
        trigger: CompactionTrigger,
        instructions: Option<&str>,
        hooks: Arc<dyn crate::hooks::Hooks>,
    ) -> CompactionOutcome {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = crate::turn::EventSink::from(tx).with_hooks(hooks);
        let ctx = CompactionContext {
            provider,
            store: self.store.as_ref(),
            sink: &sink,
            cancel: None,
            session_provider: "p",
            session_model: "session-model",
            config_dir: None,
            project_files: false,
            prompt: None,
            cwd: &self.dir,
            reserve: None,
            pricing: &Default::default(),
        };
        let mut session = self.session.lock().await;
        compact(&ctx, &settings(), &mut session, trigger, instructions)
            .await
            .expect("compaction saves")
    }
}

#[tokio::test]
async fn a_skip_stops_a_compaction_before_the_summary_request() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let provider = ScriptedProvider::new(vec![summary_reply("s")]);
    let hook = CompactHook::new(rb_schema::hook::CompactDirective::Skip {
        reason: "wait".to_string(),
    });

    let outcome = harness
        .compact_hooked(&provider, CompactionTrigger::Auto, None, hook.clone())
        .await;

    assert_eq!(outcome, CompactionOutcome::Skipped("wait".to_string()));
    assert_eq!(provider.calls(), 0);
    assert_eq!(hook.seen.lock().unwrap().len(), 1);
    assert!(hook.after.lock().unwrap().is_empty());
}

/// A request the provider refused for its length has to shrink, so a skip
/// does not stop that compaction.
#[tokio::test]
async fn a_skip_does_not_stop_a_compaction_the_provider_demands() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let provider = ScriptedProvider::new(vec![summary_reply("s")]);
    let hook = CompactHook::new(rb_schema::hook::CompactDirective::Skip {
        reason: "wait".to_string(),
    });

    let outcome = harness
        .compact_hooked(&provider, CompactionTrigger::Overflow, None, hook.clone())
        .await;

    assert_eq!(outcome, CompactionOutcome::Compacted);
    assert_eq!(provider.calls(), 1);
    assert_eq!(hook.after.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn hook_instructions_join_the_users_focus() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let provider = ScriptedProvider::new(vec![summary_reply("s")]);
    let hook = CompactHook::new(rb_schema::hook::CompactDirective::Instructions(
        "keep the schema".to_string(),
    ));

    let outcome = harness
        .compact_hooked(
            &provider,
            CompactionTrigger::Manual,
            Some("focus on tests"),
            hook,
        )
        .await;

    assert_eq!(outcome, CompactionOutcome::Compacted);
    let input = message_text(&provider.requests()[0].messages[0]);
    assert!(
        input.contains("<instructions>\nfocus on tests\n\nkeep the schema\n</instructions>"),
        "{input}"
    );
}

/// A summary from a hook still carries what a compaction inside a tool round
/// must keep: the latest request and its results, verbatim.
#[tokio::test]
async fn a_hook_summary_in_a_tool_round_still_carries_the_round() {
    let mut messages = long_conversation(2, 100);
    messages.push(user("the latest request"));
    messages.push(call("c9", "read_file", serde_json::json!({"path": "a.rs"})));
    messages.push(result("c9", "read_file", "fn main() {}"));
    let harness = Harness::new(messages, 1_000);
    let provider = ScriptedProvider::new(vec![summary_reply("unused")]);
    let hook = CompactHook::new(rb_schema::hook::CompactDirective::Summary(
        "hook summary".to_string(),
    ));

    let outcome = harness
        .compact_hooked(&provider, CompactionTrigger::Auto, None, hook)
        .await;

    assert_eq!(outcome, CompactionOutcome::Compacted);
    assert_eq!(provider.calls(), 0);
    let marker = harness.messages().await.pop().expect("a boundary");
    let ContentBlock::Compaction { summary, model, .. } = boundary_of(&marker) else {
        panic!("not a boundary");
    };
    assert!(summary.starts_with("hook summary"), "{summary}");
    assert!(summary.contains("the latest request"), "{summary}");
    assert!(summary.contains("fn main() {}"), "{summary}");
    assert_eq!(model, "hook");
}

// ---- clearing old tool outputs ----------------------------------------------

/// The settings of `settings()` give an 80k usable window: clearing protects
/// the newest 20k tokens of output, needs 10k saved, and the threshold is
/// 68k. A read of `BIG` chars is 10k tokens.
const BIG: usize = 40_000;

/// `turns` reads of `BIG` chars, each answered, then a new user message.
fn big_reads(turns: usize) -> Vec<TranscriptMessage> {
    let mut messages = long_conversation(turns, BIG);
    messages.push(user("now what?"));
    messages
}

fn result_of(id: &str, name: &str, input: serde_json::Value, output: &str) -> TranscriptMessage {
    TranscriptMessage::new(
        Role::Tool,
        vec![ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            output: output.to_string(),
            is_error: false,
            tool_name: Some(name.to_string()),
            input: Some(input),
            display: None,
            modified_by: Vec::new(),
            cleared_at: None,
            images: Vec::new(),
        }],
    )
}

/// The ids an `OutputsCleared` marker names, oldest first.
fn cleared_ids(message: &TranscriptMessage) -> Vec<String> {
    message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::OutputsCleared { tool_use_ids, .. } => Some(tool_use_ids.clone()),
            _ => None,
        })
        .expect("an OutputsCleared marker")
}

/// The ids of the results a request carries as cleared.
fn sent_as_cleared(messages: &[ProviderMessage]) -> Vec<String> {
    messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                cleared_at: Some(_),
                ..
            } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

fn has_boundary(messages: &[TranscriptMessage]) -> bool {
    messages.iter().any(|m| {
        m.content
            .iter()
            .any(|block| matches!(block, ContentBlock::Compaction { .. }))
    })
}

#[tokio::test]
async fn an_automatic_compaction_clears_old_outputs_and_writes_no_summary() {
    let harness = Harness::new(big_reads(8), 75_000);
    harness.session.lock().await.context_breakdown = Some(rb_schema::status::ContextBreakdown {
        messages: 75_000,
        ..Default::default()
    });
    let before = harness.messages().await;
    let provider = ScriptedProvider::new(vec![summary_reply("never asked")]);

    let (outcome, events) = harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;

    assert_eq!(outcome, CompactionOutcome::Cleared);
    assert_eq!(provider.calls(), 0, "clearing was enough");
    let messages = harness.messages().await;
    assert_eq!(messages.len(), before.len() + 1);
    let marker = messages.last().unwrap();
    assert!(matches!(marker.role, Role::System));
    // The newest two outputs fit the protected budget. The rest go.
    let expected: Vec<String> = (0..6).map(|n| format!("call-{n}")).collect();
    assert_eq!(cleared_ids(marker), expected);
    assert!(!has_boundary(&messages), "no summary, no boundary");
    // The stored outputs are as the tools wrote them.
    assert_eq!(messages[..before.len()], before[..]);

    // The request carries the marker's calls as cleared, and no others.
    let sent = provider_messages(&messages);
    assert_eq!(sent_as_cleared(&sent), expected);
    assert!(!sent.iter().any(|m| matches!(m.role, Role::System)));
    // The context figure fell with the clear.
    let session = harness.session.lock().await;
    assert!(session.last_context_tokens < 25_000, "{session:?}");
    assert_eq!(context_estimate(&session), session.last_context_tokens);
    assert_eq!(session.context_breakdown, None);
    let context_tokens = session.last_context_tokens;
    drop(session);

    // The client was told about the marker as a message, with no summary
    // spinner.
    assert!(events.iter().any(|event| matches!(
        event,
        TurnEvent::MessageAdded { message } if message.id == marker.id
    )));
    assert!(!events.iter().any(|event| matches!(
        event,
        TurnEvent::CompactionStarted { .. } | TurnEvent::CompactionFinished { .. }
    )));

    // A reload sends the same request.
    let persisted = harness.persisted().await;
    assert_eq!(wire(&provider_messages(&persisted.messages)), wire(&sent));
    assert_eq!(persisted.last_context_tokens, context_tokens);
    assert_eq!(persisted.context_breakdown, None);
}

#[tokio::test]
async fn clearing_spares_recent_outputs_small_ones_and_instruction_loads() {
    let big = "z".repeat(BIG);
    let mut messages = vec![user("start")];
    let mut push_round = |id: &str, name: &str, input: serde_json::Value, output: &str| {
        messages.push(call(id, name, input.clone()));
        messages.push(result_of(id, name, input, output));
        messages.push(assistant("noted"));
    };
    push_round(
        "agents",
        "read_file",
        serde_json::json!({ "path": "/repo/AGENTS.md" }),
        &big,
    );
    push_round(
        "skill",
        "use_skill",
        serde_json::json!({ "skill": "review" }),
        &big,
    );
    push_round(
        "tiny",
        "shell",
        serde_json::json!({ "command": "true" }),
        "ok",
    );
    push_round(
        "old",
        "read_file",
        serde_json::json!({ "path": "src/old.rs" }),
        &big,
    );
    push_round(
        "middle",
        "grep",
        serde_json::json!({ "pattern": "x" }),
        &big,
    );
    push_round(
        "recent-a",
        "read_file",
        serde_json::json!({ "path": "src/a.rs" }),
        &big,
    );
    push_round(
        "recent-b",
        "read_file",
        serde_json::json!({ "path": "src/b.rs" }),
        &big,
    );
    messages.push(user("go on"));
    let harness = Harness::new(messages, 75_000);
    let provider = ScriptedProvider::new(vec![summary_reply("never asked")]);

    let (outcome, _) = harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;

    assert_eq!(outcome, CompactionOutcome::Cleared);
    let messages = harness.messages().await;
    assert_eq!(cleared_ids(messages.last().unwrap()), ["old", "middle"]);
}

/// Regression: stage one sized a result by its text alone, so a session
/// that filled up with pictures never cleared any and went straight to a
/// summary.
#[tokio::test]
async fn results_that_weigh_in_pictures_are_cleared_by_their_weight() {
    let picture = rb_schema::transcript::ImageRef {
        hash: "a".repeat(64),
        media_type: "image/jpeg".into(),
        bytes: 200 * 1024,
        width: 1568,
        height: 980,
        name: Some("shot.png".into()),
        original: None,
    };
    let mut messages = vec![user("start")];
    for n in 0..8 {
        let id = format!("shot-{n}");
        let input = serde_json::json!({ "path": format!("shot-{n}.png") });
        messages.push(call(&id, "read_file", input.clone()));
        let mut result = result_of(
            &id,
            "read_file",
            input,
            "[image file: png. It is attached.]",
        );
        if let ContentBlock::ToolResult { images, .. } = &mut result.content[0] {
            *images = vec![picture.clone(); 6];
        }
        messages.push(result);
        messages.push(assistant("noted"));
    }
    messages.push(user("go on"));
    let harness = Harness::new(messages, 75_000);
    let provider = ScriptedProvider::new(vec![summary_reply("never asked")]);

    let (outcome, _) = harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;

    assert_eq!(outcome, CompactionOutcome::Cleared);
    assert_eq!(provider.calls(), 0, "clearing was enough");
    // The newest two results fill the protected budget. The rest go.
    let messages = harness.messages().await;
    let expected: Vec<String> = (0..6).map(|n| format!("shot-{n}")).collect();
    assert_eq!(cleared_ids(messages.last().unwrap()), expected);
}

#[tokio::test]
async fn results_the_model_has_not_read_yet_are_never_cleared() {
    // The model asked for a huge output and is about to read it. It is the
    // newest output, so it uses up the protected budget, and older outputs
    // go in its place.
    let mut messages = long_conversation(3, BIG);
    messages.push(user("read the big one"));
    messages.push(call(
        "fresh",
        "read_file",
        serde_json::json!({ "path": "big.txt" }),
    ));
    messages.push(result("fresh", "read_file", &"q".repeat(4 * BIG)));
    // The provider's figure covers what was sent; the fresh output adds 40k.
    let harness = Harness::new(messages, 45_000);
    let provider = ScriptedProvider::new(vec![summary_reply("never asked")]);

    let (outcome, _) = harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;

    assert_eq!(outcome, CompactionOutcome::Cleared);
    let messages = harness.messages().await;
    assert_eq!(
        cleared_ids(messages.last().unwrap()),
        ["call-0", "call-1", "call-2"]
    );
}

#[tokio::test]
async fn a_conversation_clearing_cannot_shrink_is_summarized() {
    // Six small outputs: all of them fit the protected budget.
    let mut messages = long_conversation(6, 8_000);
    messages.push(user("next"));
    let harness = Harness::new(messages, 75_000);
    let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nread files")]);

    let (outcome, _) = harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;

    assert_eq!(outcome, CompactionOutcome::Compacted);
    assert_eq!(provider.calls(), 1);
    let messages = harness.messages().await;
    assert!(has_boundary(&messages));
    assert!(!messages.iter().any(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::OutputsCleared { .. }))
    }));
}

#[tokio::test]
async fn a_clear_that_leaves_the_context_over_the_threshold_is_not_made() {
    // Clearing frees 60k of 140k: 80k is still past the 68k threshold. The
    // summary replaces the outputs anyway, so nothing is cleared first.
    let harness = Harness::new(big_reads(8), 140_000);
    let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nread files")]);

    let (outcome, _) = harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;

    assert_eq!(outcome, CompactionOutcome::Compacted);
    let messages = harness.messages().await;
    assert!(!messages.iter().any(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::OutputsCleared { .. }))
    }));
}

#[tokio::test]
async fn a_manual_or_overflow_compaction_summarizes_without_clearing() {
    for trigger in [CompactionTrigger::Manual, CompactionTrigger::Overflow] {
        let harness = Harness::new(big_reads(8), 75_000);
        let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nread files")]);

        let (outcome, _) = harness
            .compact(&provider, &settings(), trigger, None, None)
            .await;

        assert_eq!(outcome, CompactionOutcome::Compacted, "{trigger:?}");
        assert_eq!(provider.calls(), 1, "{trigger:?}");
        assert!(
            !harness.messages().await.iter().any(|m| m
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::OutputsCleared { .. }))),
            "{trigger:?}"
        );
    }
}

#[tokio::test]
async fn a_hook_skip_or_summary_comes_before_clearing() {
    let harness = Harness::new(big_reads(8), 75_000);
    let provider = ScriptedProvider::new(vec![summary_reply("never asked")]);
    let skip = CompactHook::new(rb_schema::hook::CompactDirective::Skip {
        reason: "wait".to_string(),
    });
    let outcome = harness
        .compact_hooked(&provider, CompactionTrigger::Auto, None, skip)
        .await;
    assert_eq!(outcome, CompactionOutcome::Skipped("wait".to_string()));
    assert_eq!(harness.messages().await.len(), big_reads(8).len());

    // A hook that writes the summary owns the strategy.
    let summary = CompactHook::new(rb_schema::hook::CompactDirective::Summary(
        "hook summary".to_string(),
    ));
    let outcome = harness
        .compact_hooked(&provider, CompactionTrigger::Auto, None, summary)
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);
    assert!(has_boundary(&harness.messages().await));
}

#[tokio::test]
async fn a_second_clear_names_only_what_the_first_left() {
    let harness = Harness::new(big_reads(8), 75_000);
    let provider = ScriptedProvider::new(vec![summary_reply("never asked")]);
    harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;
    {
        // The conversation goes on: two more rounds, and the context grows
        // back past the threshold.
        let mut session = harness.session.lock().await;
        for turn in 8..10 {
            let id = format!("call-{turn}");
            session.messages.push(call(
                &id,
                "read_file",
                serde_json::json!({ "path": format!("src/file{turn}.rs") }),
            ));
            session
                .messages
                .push(result(&id, "read_file", &"x".repeat(BIG)));
            session.messages.push(assistant("fine"));
        }
        session.last_context_tokens = 75_000;
    }

    let (outcome, _) = harness
        .compact(&provider, &settings(), CompactionTrigger::Auto, None, None)
        .await;

    assert_eq!(outcome, CompactionOutcome::Cleared);
    let messages = harness.messages().await;
    // The two that were protected before and two more rounds on are no longer
    // the newest.
    assert_eq!(cleared_ids(messages.last().unwrap()), ["call-6", "call-7"]);
    assert_eq!(sent_as_cleared(&provider_messages(&messages)).len(), 8);
}

#[tokio::test]
async fn the_loop_clears_before_a_request_near_the_window() {
    let harness = Harness::new(big_reads(8), 75_000);
    let provider = ScriptedProvider::new(vec![reply("fine", 9_000)]);

    let (result, events) = harness.run_turn(provider.clone(), settings()).await;
    result.expect("turn");

    // One request, the turn's own: no summary was written.
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let sent = &requests[0].messages;
    assert_eq!(sent_as_cleared(sent).len(), 6);
    assert_eq!(message_text(sent.last().unwrap()), "now what?");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, TurnEvent::CompactionStarted { .. }))
    );
    assert!(!has_boundary(&harness.messages().await));
    // The reply's usage replaces the estimate, and the next request does not
    // clear again.
    assert_eq!(harness.persisted().await.last_context_tokens, 9_010);
}

#[tokio::test]
async fn a_request_still_refused_after_a_clear_gets_its_summary() {
    let harness = Harness::new(big_reads(8), 75_000);
    let provider = ScriptedProvider::new(vec![
        // The cleared request is refused anyway.
        Script::SendFails(overflow()),
        summary_reply("## Goal\nread files"),
        reply("done", 3_000),
    ]);

    let (result, events) = harness.run_turn(provider.clone(), settings()).await;

    result.expect("the retry succeeds");
    assert_eq!(provider.calls(), 3);
    assert!(events.iter().any(|e| matches!(
        e,
        TurnEvent::CompactionFinished {
            trigger: CompactionTrigger::Overflow,
            ..
        }
    )));
    let messages = harness.messages().await;
    assert!(has_boundary(&messages));
    assert!(
        messages.iter().any(|m| m
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::OutputsCleared { .. }))),
        "the clear stays in the transcript"
    );
    let retried = provider.requests().pop().unwrap();
    assert!(message_text(&retried.messages[0]).contains("<summary>"));
}

// ---- the preserve map -------------------------------------------------------

fn preserving(
    directive: rb_schema::hook::CompactDirective,
    pairs: &[(&str, serde_json::Value)],
) -> Arc<CompactHook> {
    CompactHook::replying(rb_schema::hook::CompactReply {
        directive,
        preserve: pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect(),
    })
}

#[tokio::test]
async fn preserved_keys_land_on_the_boundary_and_reach_compact_after() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let provider = ScriptedProvider::new(vec![summary_reply("s")]);
    let hook = preserving(
        rb_schema::hook::CompactDirective::Default,
        &[
            ("todo", serde_json::json!({ "open": ["parser"] })),
            ("plan", serde_json::json!("plan.md")),
        ],
    );

    let outcome = harness
        .compact_hooked(&provider, CompactionTrigger::Manual, None, hook.clone())
        .await;

    assert_eq!(outcome, CompactionOutcome::Compacted);
    let marker = harness.messages().await.pop().unwrap();
    let ContentBlock::Compaction { preserve, .. } = boundary_of(&marker) else {
        panic!("not a boundary");
    };
    assert_eq!(
        serde_json::to_value(preserve).unwrap(),
        serde_json::json!({ "plan": "plan.md", "todo": { "open": ["parser"] } })
    );
    {
        let after = hook.after.lock().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].preserve, *preserve);
    }
    // And it survives a reload.
    let persisted = harness.persisted().await;
    let ContentBlock::Compaction {
        preserve: stored, ..
    } = boundary_of(persisted.messages.last().unwrap())
    else {
        panic!("not a boundary");
    };
    assert_eq!(stored, preserve);
}

#[tokio::test]
async fn preserve_rides_with_a_hook_written_summary_and_is_dropped_by_a_skip() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let provider = ScriptedProvider::new(vec![summary_reply("never asked")]);
    let skip = preserving(
        rb_schema::hook::CompactDirective::Skip {
            reason: "wait".to_string(),
        },
        &[("k", serde_json::json!(1))],
    );
    let outcome = harness
        .compact_hooked(&provider, CompactionTrigger::Auto, None, skip.clone())
        .await;
    assert_eq!(outcome, CompactionOutcome::Skipped("wait".to_string()));
    assert!(skip.after.lock().unwrap().is_empty());

    let written = preserving(
        rb_schema::hook::CompactDirective::Summary("hook summary".to_string()),
        &[("k", serde_json::json!(2))],
    );
    let outcome = harness
        .compact_hooked(&provider, CompactionTrigger::Auto, None, written.clone())
        .await;
    assert_eq!(outcome, CompactionOutcome::Compacted);
    let marker = harness.messages().await.pop().unwrap();
    let ContentBlock::Compaction { preserve, .. } = boundary_of(&marker) else {
        panic!("not a boundary");
    };
    assert_eq!(preserve["k"], 2);
}

#[tokio::test]
async fn an_oversized_preserve_entry_is_left_out() {
    let harness = Harness::new(long_conversation(3, 100), 1_000);
    let provider = ScriptedProvider::new(vec![summary_reply("s")]);
    let hook = preserving(
        rb_schema::hook::CompactDirective::Default,
        &[
            ("a_small", serde_json::json!("kept")),
            ("b_huge", serde_json::json!("x".repeat(100_000))),
            ("c_small", serde_json::json!("also kept")),
        ],
    );

    harness
        .compact_hooked(&provider, CompactionTrigger::Manual, None, hook.clone())
        .await;

    let marker = harness.messages().await.pop().unwrap();
    let ContentBlock::Compaction { preserve, .. } = boundary_of(&marker) else {
        panic!("not a boundary");
    };
    assert_eq!(preserve.keys().collect::<Vec<_>>(), ["a_small", "c_small"]);
    assert_eq!(hook.after.lock().unwrap()[0].preserve, *preserve);
}

// ---- tuning knobs (rb.opt.compaction) ---------------------------------------

fn with_limits(edit: impl FnOnce(&mut CompactionLimits)) -> CompactionSettings {
    let mut limits = CompactionLimits::default();
    edit(&mut limits);
    CompactionSettings {
        limits,
        ..settings()
    }
}

#[test]
fn the_default_limits_are_the_numbers_compaction_always_used() {
    let limits = CompactionLimits::default();
    assert_eq!(limits.prune_output_chars, 4_000);
    assert_eq!(limits.tool_input_chars, 1_500);
    assert_eq!(limits.latest_request_chars, 8_000);
    assert_eq!(limits.summary_max_tokens, 16_000);
    assert_eq!(limits.output_reserve_tokens, 20_000);
    assert!(limits.clear_enabled);
    assert_eq!(limits.clear_protect_tokens, 40_000);
    assert_eq!(limits.clear_min_saved_tokens, 20_000);
    assert_eq!(limits.clear_min_result_tokens, 200);
}

#[test]
fn limits_from_options_are_clamped_into_their_range() {
    let options = rb_schema::config::CompactionOptions {
        prune_output_chars: 1,
        summary_max_tokens: u32::MAX,
        clear: rb_schema::config_compaction::ClearOptions {
            protect_tokens: 0,
            min_result_tokens: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let limits = CompactionLimits::from_options(&options);
    assert_eq!(limits.prune_output_chars, 200);
    assert_eq!(limits.summary_max_tokens, 128_000);
    assert_eq!(limits.clear_protect_tokens, 1_000);
    assert_eq!(limits.clear_min_result_tokens, 1);
}

#[test]
fn prune_and_input_limits_change_what_the_summarizer_reads() {
    let output = "line\n".repeat(2_000);
    let kept = render_for_summary(
        &result("t1", "shell", &output),
        &CompactionLimits {
            prune_output_chars: 20_000,
            ..CompactionLimits::default()
        },
    )
    .unwrap();
    assert!(kept.contains("line\nline"), "10000 chars fit a 20000 limit");
    let pruned = render_for_summary(
        &result("t1", "shell", &output),
        &CompactionLimits {
            prune_output_chars: 200,
            ..CompactionLimits::default()
        },
    )
    .unwrap();
    assert!(pruned.contains("[output pruned: 2000 lines, 10000 chars]"));

    let call = TranscriptMessage::new(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "edit_file".into(),
            input: serde_json::json!({ "new": "n".repeat(3_000) }),
            preview: None,
        }],
    );
    let short = render_for_summary(
        &call,
        &CompactionLimits {
            tool_input_chars: 100,
            ..CompactionLimits::default()
        },
    )
    .unwrap();
    let long = render_for_summary(&call, &CompactionLimits::default()).unwrap();
    assert!(short.len() < 200, "{}", short.len());
    assert!(long.len() > 1_500, "{}", long.len());
}

#[test]
fn the_latest_request_limit_cuts_the_carried_user_message() {
    let messages = vec![user(&"q".repeat(3_000))];
    let carried = |limit: usize| {
        latest_user_request(
            &messages,
            &CompactionLimits {
                latest_request_chars: limit,
                ..CompactionLimits::default()
            },
        )
        .unwrap()
    };
    assert!(carried(500).len() < 600);
    assert!(carried(8_000).len() > 3_000);
}

#[test]
fn the_output_reserve_limit_sets_the_usable_window() {
    let settings = with_limits(|l| l.output_reserve_tokens = 10_000);
    assert_eq!(settings.usable_window(None), Some(90_000));
    // A model's own output limit still wins over the default reserve.
    assert_eq!(settings.usable_window(Some(5_000)), Some(95_000));
}

#[tokio::test]
async fn the_summary_budget_limit_sets_the_summary_request() {
    for (limit, expected) in [(4_000, 4_000), (16_000, 16_000)] {
        let harness = Harness::new(long_conversation(6, 6_000), 70_000);
        let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nx")]);
        let settings = with_limits(|l| l.summary_max_tokens = limit);

        let (outcome, _) = harness
            .compact(&provider, &settings, CompactionTrigger::Manual, None, None)
            .await;

        assert_eq!(outcome, CompactionOutcome::Compacted);
        assert_eq!(provider.requests()[0].max_tokens, Some(expected));
    }
}

#[tokio::test]
async fn turning_the_clear_stage_off_summarizes_instead() {
    let harness = Harness::new(big_reads(8), 75_000);
    let provider = ScriptedProvider::new(vec![summary_reply("## Goal\nread files")]);
    let settings = with_limits(|l| l.clear_enabled = false);

    let (outcome, _) = harness
        .compact(&provider, &settings, CompactionTrigger::Auto, None, None)
        .await;

    assert_eq!(outcome, CompactionOutcome::Compacted);
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn the_clear_protect_limit_sets_how_many_new_outputs_stay() {
    let cleared_with = |protect: u32| {
        let big = move || {
            let harness = Harness::new(big_reads(8), 75_000);
            let provider = ScriptedProvider::new(vec![summary_reply("never asked")]);
            let settings = with_limits(|l| l.clear_protect_tokens = protect);
            (harness, provider, settings)
        };
        async move {
            let (harness, provider, settings) = big();
            let (outcome, _) = harness
                .compact(&provider, &settings, CompactionTrigger::Auto, None, None)
                .await;
            assert_eq!(outcome, CompactionOutcome::Cleared);
            cleared_ids(harness.messages().await.last().unwrap()).len()
        }
    };
    let default = cleared_with(40_000).await;
    let tight = cleared_with(1_000).await;
    assert_eq!(default, 6, "the default keeps the newest two outputs");
    assert!(tight > default, "{tight} cleared with a small protect");
}

// ---- the request breakdown --------------------------------------------------

fn tool_descriptor() -> rb_schema::tool::ToolDescriptor {
    use rb_schema::tool::{Concurrency, ToolCategory, ToolDescriptor, ToolPermissionSpec};
    ToolDescriptor {
        name: "read_file".into(),
        description: "Reads a file.".into(),
        input_schema: serde_json::json!({ "type": "object", "properties": {} }),
        category: ToolCategory::Other,
        permission: ToolPermissionSpec {
            category: ToolCategory::Other,
            params: Vec::new(),
        },
        concurrency: Concurrency::default(),
    }
}

fn request_with_tools(tools: Vec<rb_schema::tool::ToolDescriptor>) -> ProviderRequest {
    ProviderRequest {
        model: "m".into(),
        system: vec![SystemBlock {
            text: "s".repeat(400),
            cache: false,
        }],
        messages: vec![
            ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "x".repeat(80),
                }],
            },
            // A system message of the transcript is display-only: the request
            // does not carry it, so it counts nowhere.
            ProviderMessage {
                role: Role::System,
                content: vec![ContentBlock::Text {
                    text: "z".repeat(400),
                }],
            },
            ProviderMessage {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "y".repeat(24),
                    },
                    ContentBlock::Text {
                        text: "y".repeat(16),
                    },
                ],
            },
            ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Image(rb_schema::transcript::ImageRef {
                    hash: "h".repeat(64),
                    media_type: "image/png".into(),
                    bytes: 4_000,
                    width: 1_000,
                    height: 750,
                    name: Some("Image #1".into()),
                    original: None,
                })],
            },
        ],
        tools,
        ..Default::default()
    }
}

#[test]
fn the_injected_skill_catalog_is_distinct_from_other_notes() {
    let mut skills = note("catalog");
    let ContentBlock::Reminder { kind, key, .. } = &mut skills.content[0] else {
        unreachable!()
    };
    *kind = "skills".into();
    *key = "core.skills".into();
    let catalog = tokens_for_chars(block_chars(&skills.content[0], &Cleared::new()));
    let messages = vec![skills, note("status")];
    let request = ProviderRequest {
        messages: provider_messages(&messages),
        ..Default::default()
    };
    let parts = request_breakdown(&request, &messages).parts.unwrap();
    assert_eq!(parts.skill_list, catalog);
    assert!(parts.notes > 0);
    assert_eq!(parts.skills, 0);
}

#[test]
fn context_separates_summary_skill_and_tool_content_without_counting_it_twice() {
    let messages = vec![
        marker(None),
        user("test"),
        call("a", "use_skill", serde_json::json!({})),
        result_of("a", "use_skill", serde_json::json!({}), "list"),
        call("b", "use_skill", serde_json::json!({"skill":"review"})),
        result_of(
            "b",
            "use_skill",
            serde_json::json!({"skill":"review"}),
            "rule",
        ),
        TranscriptMessage::new(
            Role::User,
            vec![ContentBlock::SkillInvocation {
                name: "check".into(),
                args: String::new(),
                prompt: "body".into(),
            }],
        ),
        result("c", "read_file", "file"),
    ];
    let request = ProviderRequest {
        messages: provider_messages(&messages),
        ..Default::default()
    };
    let breakdown = request_breakdown(&request, &messages);
    let parts = breakdown.parts.as_ref().unwrap();
    assert_eq!(parts.user, 1);
    assert_eq!(parts.skill_list, 1);
    assert_eq!(parts.skills, 2);
    assert_eq!(parts.tool_results, 1);
    assert!(parts.tool_calls > 0 && parts.summary > 0);
    assert_eq!(parts.framing, 8 * 6);
    let expected = request
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .map(|b| tokens_for_chars(block_chars(b, &Cleared::new())) + 6)
        .sum::<u32>();
    assert_eq!(parts.total(), expected);
    assert_eq!(breakdown.messages, expected);
    let without_boundary = request_breakdown(&request, &[]).parts.unwrap();
    assert_eq!(without_boundary.summary, 0);
    assert_eq!(without_boundary.user, parts.summary + 1);
}

#[test]
fn the_request_breakdown_counts_each_category_where_the_request_is_assembled() {
    let breakdown = request_breakdown(&request_with_tools(vec![tool_descriptor()]), &[]);
    // The system prompt: 400 chars at four a token.
    assert_eq!(breakdown.system, 100);
    let parts = breakdown.parts.as_ref().expect("detailed attribution");
    assert_eq!((parts.user, parts.assistant, parts.framing), (20, 10, 20));
    assert_eq!(parts.total(), breakdown.messages);
    // The messages: their text, with the framing the estimator adds — 4 a
    // message and 2 a block, the picture's own framing included — and the
    // system message left out.
    assert_eq!(
        breakdown.messages,
        (20 + 4 + 2) + (10 + 4 + 2 + 2) + (4 + 2)
    );
    // The picture: 1000 * 750 pixels at 750 a token.
    assert_eq!(breakdown.attachments, 1_000);
    // The tool schemas: what their JSON costs, so what the provider sends.
    assert!(breakdown.tools > 0);
    assert_eq!(
        request_breakdown(&request_with_tools(Vec::new()), &[]).tools,
        1,
        "an empty tool list still serializes as `[]`"
    );
    assert_eq!(
        breakdown.total(),
        100 + breakdown.messages + breakdown.attachments + breakdown.tools
    );
}
