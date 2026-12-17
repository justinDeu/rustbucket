//! The TUI side of compaction: the `/compact` command, the divider in the
//! transcript, and the events that drive the spinner.

use crate::diagnostics::UiDiagnostics;
use crate::events::reduce_server_event;
use crate::lua::UiLuaHost;
use crate::render_tree::RenderNode;
use crate::state::TuiSnapshot;
use rb_ipc::{CompactionTrigger, ContentBlock, Role, ServerEvent, TranscriptMessage};

fn host() -> UiLuaHost {
    let host = UiLuaHost::new().expect("UiLuaHost::new ok");
    host.load_stdlib().expect("load_stdlib ok");
    host
}

fn collect_text(node: &RenderNode) -> String {
    fn walk(node: &RenderNode, out: &mut String) {
        match node {
            RenderNode::Text(text) => {
                out.push_str(&text.text);
                out.push('\n');
            }
            RenderNode::Line(line) => {
                for span in &line.spans {
                    out.push_str(&span.text);
                }
                out.push('\n');
            }
            RenderNode::VStack(stack) | RenderNode::HStack(stack) => {
                for child in &stack.children {
                    walk(child, out);
                }
            }
            RenderNode::Card(card) => {
                if let Some(title) = &card.title {
                    out.push_str(title);
                    out.push('\n');
                }
                for child in &card.children {
                    walk(child, out);
                }
            }
            RenderNode::List(list) => {
                for item in &list.items {
                    walk(item, out);
                }
            }
            _ => {}
        }
    }
    let mut out = String::new();
    walk(node, &mut out);
    out
}

/// `/compact` is a command of the daemon, listed by `ListCommands` and run by
/// `RunCommand`: the UI's own plugin registers no command of that name, and
/// the palette gets it from the roster.
#[test]
fn compact_is_not_a_ui_command() {
    let result = host().call_command(
        "command.compact.run",
        serde_json::json!({ "session_id": "s1", "args": [] }),
    );
    assert!(result.is_err(), "the UI plugin has no compact command");
}

fn boundary_message() -> serde_json::Value {
    serde_json::to_value(TranscriptMessage {
        id: "m1".to_string(),
        role: Role::System,
        content: vec![ContentBlock::Compaction {
            summary: "## Goal\nShip the parser.".to_string(),
            trigger: CompactionTrigger::Auto,
            first_kept_id: None,
            tokens_before: 142_000,
            tokens_after: 18_000,
            summarized_messages: 40,
            files_read: vec![],
            files_modified: vec![],
            model: "m".to_string(),
            preserve: Default::default(),
        }],
        created_at: 0,
    })
    .unwrap()
}

fn render_transcript(
    host: &UiLuaHost,
    folds: serde_json::Value,
    streaming: serde_json::Value,
) -> String {
    render_transcript_at(host, 100, folds, streaming)
}

fn render_transcript_at(
    host: &UiLuaHost,
    width: u16,
    folds: serde_json::Value,
    streaming: serde_json::Value,
) -> String {
    render_messages_at(host, width, vec![boundary_message()], folds, streaming)
}

fn render_messages_at(
    host: &UiLuaHost,
    width: u16,
    messages: Vec<serde_json::Value>,
    folds: serde_json::Value,
    streaming: serde_json::Value,
) -> String {
    let renderer = {
        let panels = host.registries.panels.lock().unwrap();
        panels
            .get("transcript")
            .and_then(|panel| panel.renderer_id.clone())
            .expect("transcript panel renderer")
    };
    let node = host
        .call_panel_render(
            &renderer,
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": width, "height": 24 },
                "scroll_offset": 0,
                "mode": "normal",
                "waiting_ms": 0,
                "folds": folds,
                "state": {
                    "transcript": {
                        "messages": messages,
                        "streaming": streaming,
                    }
                }
            }),
        )
        .expect("panel render ok");
    collect_text(&node)
}

fn idle() -> serde_json::Value {
    serde_json::json!({ "text": "", "thinking": "", "tool_uses": [], "waiting": false })
}

#[test]
fn boundary_renders_as_a_divider_with_the_summary_folded() {
    let host = host();
    let collapsed = render_transcript(&host, serde_json::json!({}), idle());
    assert!(collapsed.contains("Conversation compacted"), "{collapsed}");
    assert!(collapsed.contains("142k → 18k tokens"), "{collapsed}");
    assert!(collapsed.contains("40 messages summarized"), "{collapsed}");
    assert!(collapsed.contains("▸ summary"), "{collapsed}");
    assert!(
        !collapsed.contains("Ship the parser."),
        "folded by default: {collapsed}"
    );
    let divider = collapsed
        .lines()
        .find(|line| line.contains("Conversation compacted"))
        .unwrap();
    assert!(
        divider.trim_end().ends_with("──"),
        "the rule runs to the edge: {divider}"
    );

    // On a narrow screen the stats give way so the divider stays one row.
    let narrow = render_transcript_at(&host, 50, serde_json::json!({}), idle());
    let divider = narrow
        .lines()
        .find(|line| line.contains("Conversation compacted"))
        .unwrap();
    assert!(divider.contains("▸ summary"), "{narrow}");

    let open = render_transcript(&host, serde_json::json!({ "m1:1": true }), idle());
    assert!(open.contains("▾ summary"), "{open}");
    assert!(open.contains("Ship the parser."), "{open}");
}

#[test]
fn cleared_outputs_render_as_a_one_row_divider() {
    let host = host();
    let message = serde_json::to_value(TranscriptMessage {
        id: "m2".to_string(),
        role: Role::System,
        content: vec![ContentBlock::OutputsCleared {
            tool_use_ids: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            cleared_at: 1,
            tokens_before: 75_000,
            tokens_after: 21_000,
        }],
        created_at: 0,
    })
    .unwrap();
    let wide = render_messages_at(
        &host,
        100,
        vec![message.clone()],
        serde_json::json!({}),
        idle(),
    );
    let row = wide
        .lines()
        .find(|line| line.contains("Old tool outputs cleared"))
        .unwrap_or_else(|| panic!("no divider: {wide}"));
    assert!(row.contains("3 results"), "{row}");
    assert!(row.contains("75k → 21k tokens"), "{row}");
    assert!(row.trim_end().ends_with("──"), "{row}");
    assert!(!wide.contains("summary"), "{wide}");

    // The stats give way before the label does.
    let narrow = render_messages_at(&host, 40, vec![message], serde_json::json!({}), idle());
    let row = narrow
        .lines()
        .find(|line| line.contains("Old tool outputs cleared"))
        .unwrap_or_else(|| panic!("no divider: {narrow}"));
    assert!(!row.contains("75k"), "{row}");
}

#[test]
fn spinner_names_the_compaction() {
    let host = host();
    let text = render_transcript(
        &host,
        serde_json::json!({}),
        serde_json::json!({
            "text": "", "thinking": "", "tool_uses": [], "waiting": true, "compacting": true
        }),
    );
    assert!(text.contains("Compacting conversation..."), "{text}");
    assert!(!text.contains("Thinking..."), "{text}");
}

#[test]
fn compaction_events_drive_the_spinner_and_the_transcript() {
    let mut snapshot = TuiSnapshot::default();
    let mut diagnostics = UiDiagnostics::default();
    reduce_server_event(
        &mut snapshot,
        &mut diagnostics,
        ServerEvent::CompactionStarted {
            trigger: CompactionTrigger::Manual,
        },
    )
    .unwrap();
    assert!(snapshot.transcript.streaming.waiting);
    assert!(snapshot.transcript.streaming.compacting);

    let message: TranscriptMessage = serde_json::from_value(boundary_message()).unwrap();
    reduce_server_event(
        &mut snapshot,
        &mut diagnostics,
        ServerEvent::CompactionFinished {
            trigger: CompactionTrigger::Manual,
            message,
            last_context_tokens: 18_000,
        },
    )
    .unwrap();
    assert!(!snapshot.transcript.streaming.waiting, "/compact ends here");
    assert!(!snapshot.transcript.streaming.compacting);
    assert_eq!(snapshot.usage.last_context_tokens, 18_000);
    assert_eq!(snapshot.transcript.messages.len(), 1);

    // An automatic compaction runs inside a turn: the spinner stays.
    reduce_server_event(
        &mut snapshot,
        &mut diagnostics,
        ServerEvent::CompactionStarted {
            trigger: CompactionTrigger::Auto,
        },
    )
    .unwrap();
    reduce_server_event(
        &mut snapshot,
        &mut diagnostics,
        ServerEvent::CompactionFailed {
            trigger: CompactionTrigger::Auto,
            error: "boom".to_string(),
        },
    )
    .unwrap();
    assert!(snapshot.transcript.streaming.waiting);
    assert!(!snapshot.transcript.streaming.compacting);
    assert_eq!(
        snapshot.daemon.status, "streaming",
        "the turn goes on after a failed automatic compaction"
    );
    let note = snapshot.transcript.messages.last().unwrap();
    assert!(matches!(
        &note.content[0],
        ContentBlock::Text { text } if text == "error: compaction failed: boom"
    ));
}

#[test]
fn a_failed_manual_compaction_or_a_cancel_returns_to_ready() {
    for (trigger, error) in [
        (CompactionTrigger::Manual, "boom"),
        (CompactionTrigger::Auto, "cancelled"),
    ] {
        let mut snapshot = TuiSnapshot::default();
        let mut diagnostics = UiDiagnostics::default();
        reduce_server_event(
            &mut snapshot,
            &mut diagnostics,
            ServerEvent::CompactionStarted { trigger },
        )
        .unwrap();
        reduce_server_event(
            &mut snapshot,
            &mut diagnostics,
            ServerEvent::CompactionFailed {
                trigger,
                error: error.to_string(),
            },
        )
        .unwrap();
        assert!(!snapshot.transcript.streaming.waiting, "{error}");
        assert_eq!(snapshot.daemon.status, "ready", "{error}");
    }
}

/// The waiting spinner shows the frame the runtime put in `state.ui.spinner`
/// (the one spinner clock, `rb.opt.ui.spinner`); the panel keeps no frames
/// and no pace of its own.
#[test]
fn the_waiting_spinner_shows_the_state_spinner_frame() {
    let host = host();
    let renderer = {
        let panels = host.registries.panels.lock().unwrap();
        panels
            .get("transcript")
            .and_then(|panel| panel.renderer_id.clone())
            .expect("transcript panel renderer")
    };
    let frame_of = |frame: &str| {
        let ctx = serde_json::json!({
            "panel_id": "transcript",
            "area": { "width": 100, "height": 24 },
            "scroll_offset": 0,
            "mode": "normal",
            "waiting_ms": 250,
            "folds": {},
            "state": {
                "ui": { "spinner": frame },
                "transcript": {
                    "messages": [],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": true },
                },
            },
        });
        let node = host
            .call_panel_render(&renderer, ctx)
            .expect("panel render");
        let text = collect_text(&node);
        assert!(
            text.contains(frame),
            "the frame the state carries shows: {text}"
        );
        text
    };
    frame_of("⠙");
    frame_of("⠸");
    // Frames are data: whatever the clock's list holds shows.
    frame_of("x");
    // No frame in the state yet: the first frame stands in.
    let ctx = serde_json::json!({
        "panel_id": "transcript",
        "area": { "width": 100, "height": 24 },
        "scroll_offset": 0,
        "mode": "normal",
        "waiting_ms": 250,
        "folds": {},
        "state": { "transcript": {
            "messages": [],
            "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": true },
        } },
    });
    let node = host
        .call_panel_render(&renderer, ctx)
        .expect("panel render");
    let text = collect_text(&node);
    assert!(text.contains('⠋'), "the first frame stands in: {text}");
}
