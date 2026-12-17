//! Cutting a session back to an earlier turn, and copying it into a new one.
//!
//! A cut is always just before a user turn: a user message the person
//! typed, not a tool result and not a notice the daemon delivered on its
//! own. That boundary cannot split a tool round or a streaming message, so
//! the rest of the program never has to check what a cut leaves behind.
//!
//! Both operations are functions of a [`SessionRecord`]. They build the new
//! record and touch nothing, so the caller saves the result first and swaps
//! it in only when the save worked.

use crate::context::compact::{estimate_message, provider_messages};
use crate::session::SessionRecord;
use crate::session::entries;
use crate::session::text::{collapse, display_title};
use crate::session::transcript::{INTERRUPTED_TOOL_RESULT, answer_open_tool_calls};
use rb_schema::ipc::TurnInfo;
use rb_schema::session::{SessionLineage, SessionTitle, TitleSource, TurnSettings};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage, now_unix};
use uuid::Uuid;

/// Longest turn preview, in characters.
const PREVIEW_MAX: usize = 100;

/// A message the person started a turn with. A monitor or job notice also
/// has the user role, and belongs to the turn it woke.
pub fn is_user_turn(message: &TranscriptMessage) -> bool {
    message.role == Role::User
        && message.content.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Text { .. }
                    | ContentBlock::SkillInvocation { .. }
                    | ContentBlock::FileMention { .. }
            )
        })
}

/// What the person wrote in `message`, as they would type it again. File
/// mentions are left out: their text is in the typed words already.
pub fn prompt_text(message: &TranscriptMessage) -> String {
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => parts.push(text.clone()),
            ContentBlock::SkillInvocation { name, args, .. } => {
                parts.push(if args.is_empty() {
                    format!("/{name}")
                } else {
                    format!("/{name} {args}")
                });
            }
            _ => {}
        }
    }
    parts.join("\n")
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// The same numbering as the turn list, without constructing previews.
pub fn turn_id(record: &SessionRecord, index: usize) -> Option<&str> {
    record
        .messages
        .iter()
        .filter(|message| is_user_turn(message))
        .nth(index.checked_sub(1)?)
        .map(|message| message.id.as_str())
}

/// The session's user turns, oldest first.
pub fn user_turns(messages: &[TranscriptMessage]) -> Vec<TurnInfo> {
    let total = messages.len();
    messages
        .iter()
        .enumerate()
        .filter(|(_, message)| is_user_turn(message))
        .enumerate()
        .map(|(n, (at, message))| {
            let prompt = prompt_text(message);
            TurnInfo {
                message_id: message.id.clone(),
                index: n + 1,
                created_at: message.created_at,
                preview: collapse(first_line(&prompt), PREVIEW_MAX),
                prompt,
                images: crate::images::attached_images(&message.content),
                removed_messages: total - at,
                files_changed: 0,
                snapshot_paths: None,
            }
        })
        .collect()
}

/// `message_id` names no user turn of the session.
#[derive(Debug, PartialEq, Eq)]
pub struct UnknownTurn;

impl std::fmt::Display for UnknownTurn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("that is not a user turn of this session")
    }
}

impl std::error::Error for UnknownTurn {}

/// Where the transcript is cut for `message_id`: the index of that turn.
fn cut_index(messages: &[TranscriptMessage], message_id: &str) -> Result<usize, UnknownTurn> {
    messages
        .iter()
        .position(|m| m.id == message_id && is_user_turn(m))
        .ok_or(UnknownTurn)
}

/// The settings the turns before the cut ran under: the last entry anchored
/// on a message that is still there.
fn settings_before(record: &SessionRecord, kept: &[TranscriptMessage]) -> Vec<TurnSettings> {
    let ids: std::collections::HashSet<&str> = kept.iter().map(|m| m.id.as_str()).collect();
    record
        .turn_settings
        .iter()
        .filter(|entry| ids.contains(entry.message_id.as_str()))
        .cloned()
        .collect()
}

/// An estimate of the context `messages` take in the next request, for a
/// meter that shows something sensible until the provider reports a size.
fn context_tokens(messages: &[TranscriptMessage]) -> u32 {
    provider_messages(messages)
        .into_iter()
        .map(|m| estimate_message(&TranscriptMessage::new(m.role, m.content)))
        .fold(0, u32::saturating_add)
}

/// Record what the user turn `message_id` runs under, when that differs from
/// the turn before. A session that never changes model, effort or mode keeps
/// one entry however long it runs.
pub fn note_turn_settings(
    record: &mut SessionRecord,
    message_id: &str,
    provider: &str,
    model: &str,
    mode: &str,
) {
    let unchanged = record.turn_settings.last().is_some_and(|last| {
        last.provider == provider
            && last.model == model
            && last.mode == mode
            && last.reasoning_effort == record.reasoning_effort
    });
    if !unchanged {
        record.turn_settings.push(TurnSettings {
            message_id: message_id.to_string(),
            provider: provider.to_string(),
            model: model.to_string(),
            reasoning_effort: record.reasoning_effort,
            mode: mode.to_string(),
        });
    }
}

/// A session cut back to just before a turn.
pub struct Rewound {
    pub record: SessionRecord,
    /// Messages that left the transcript.
    pub removed: usize,
    /// What the turns that stay ran under. `None` when no turn stays or the
    /// session recorded nothing before the cut.
    pub settings: Option<TurnSettings>,
}

/// `record` cut back to just before the user turn `message_id`.
///
/// Spend stays: usage and cost are what the provider billed, and a rewind
/// does not refund it. The context size is estimated again, because the one
/// the last response reported described the longer transcript.
pub fn rewind(record: &SessionRecord, message_id: &str) -> Result<Rewound, UnknownTurn> {
    let at = cut_index(&record.messages, message_id)?;
    let mut next = record.clone();
    next.messages.truncate(at);
    // Every call before the cut was answered when its round ended. One that
    // an interrupted round left open gets its error result now, so the
    // saved transcript is valid as it stands.
    answer_open_tool_calls(&mut next.messages, INTERRUPTED_TOOL_RESULT);
    next.turn_settings = settings_before(record, &next.messages);
    next.monitors.clear();
    // What plugins kept after the cut goes with the messages. The record's
    // list is the one the store last handed out: the engine refreshes it
    // before it rewinds.
    next.entries = entries::kept(&record.entries, at);
    // The prompt the session sends stays: a rewind changes the messages,
    // not the system blocks. Epochs past the cut go with the messages.
    next.prompt_epochs.retain(|epoch| epoch.at_message <= at);
    next.revision += 1;
    next.last_context_tokens = context_tokens(&next.messages);
    next.context_breakdown = None;
    next.touch();
    let settings = next.turn_settings.last().cloned();
    Ok(Rewound {
        removed: record.messages.len() - at,
        record: next,
        settings,
    })
}

/// A new session holding a copy of `record`'s transcript up to just before
/// the user turn `cut_before`, or all of it for `None`.
///
/// The copy keeps the working directory, the workspace roots, the model, the
/// reasoning effort and the message ids, so a compaction boundary in the
/// copy still names a message that is there. It starts with no usage or
/// cost: those describe what this branch spends from here. Monitors, jobs
/// and approvals belong to the running parent and stay with it.
pub fn fork(
    record: &SessionRecord,
    cut_before: Option<&str>,
) -> Result<SessionRecord, UnknownTurn> {
    let end = match cut_before {
        Some(id) => cut_index(&record.messages, id)?,
        None => record.messages.len(),
    };
    let now = now_unix();
    let mut messages = record.messages[..end].to_vec();
    answer_open_tool_calls(&mut messages, INTERRUPTED_TOOL_RESULT);
    let turn_settings = settings_before(record, &messages);

    let mut next = SessionRecord::new(&record.provider_name, &record.model_name, "");
    next.id = Uuid::new_v4().to_string();
    next.working_dir = record.working_dir.clone();
    next.workspace_roots = record.workspace_roots.clone();
    next.reasoning_effort = record.reasoning_effort;
    // A fork of a session the user named stays the user's name to change.
    next.title = Some(SessionTitle {
        text: format!(
            "{} (fork)",
            display_title(record.title.as_ref(), &record.messages)
        ),
        source: record
            .title
            .as_ref()
            .map_or(TitleSource::Auto, |t| t.source),
    });
    if let Some(last) = turn_settings.last() {
        next.provider_name = last.provider.clone();
        next.model_name = last.model.clone();
        next.reasoning_effort = last.reasoning_effort.or(record.reasoning_effort);
    }
    next.last_context_tokens = context_tokens(&messages);
    next.messages = messages;
    next.entries = entries::kept(&record.entries, end);
    // The copy sends the prompt the original sends, so the two share the
    // provider's cached prefix.
    next.prompt = record.prompt.clone();
    next.prompt_epochs = record
        .prompt_epochs
        .iter()
        .filter(|epoch| epoch.at_message <= end)
        .cloned()
        .collect();
    next.turn_settings = turn_settings;
    next.lineage = Some(SessionLineage {
        parent_session_id: record.id.clone(),
        cut_before_message_id: cut_before.map(str::to_string),
        copied_turns: Some(next.messages.iter().filter(|m| is_user_turn(m)).count()),
        forked_at: now,
    });
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::transcript::MonitorStatus;

    fn tool_round(id: &str) -> Vec<TranscriptMessage> {
        vec![
            TranscriptMessage::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: id.to_string(),
                    name: "shell".to_string(),
                    input: serde_json::json!({}),
                    preview: None,
                }],
            ),
            TranscriptMessage::new(
                Role::Tool,
                vec![ContentBlock::ToolResult {
                    tool_use_id: id.to_string(),
                    output: "ok".to_string(),
                    is_error: false,
                    tool_name: Some("shell".to_string()),
                    input: None,
                    display: None,
                    modified_by: Vec::new(),
                    cleared_at: None,
                    images: Vec::new(),
                }],
            ),
        ]
    }

    /// Four turns. Turn 2 runs a tool, turn 3 has a monitor wake in it.
    fn session() -> SessionRecord {
        let mut record = SessionRecord::new("anthropic", "model-b", "/work");
        record.id = "parent".to_string();
        record.usage_total.input_tokens = 900;
        record.cost_usd = Some(1.5);
        record.reasoning_effort = Some(rb_schema::model::ReasoningEffort::High);
        for n in 1..=4 {
            let mut user = TranscriptMessage::user_text(format!("turn {n}\nsecond line"));
            user.id = format!("u{n}");
            record.messages.push(user);
            if n == 2 {
                record.messages.extend(tool_round("call-2"));
            }
            if n == 3 {
                record.messages.push(TranscriptMessage::new(
                    Role::User,
                    vec![ContentBlock::MonitorNotice {
                        id: "mon".to_string(),
                        command: "true".to_string(),
                        status: MonitorStatus::default(),
                        last_output: None,
                        checks: 1,
                        elapsed_seconds: 1,
                    }],
                ));
            }
            let mut answer = TranscriptMessage::assistant_text(format!("answer {n}"));
            answer.id = format!("a{n}");
            record.messages.push(answer);
        }
        record.turn_settings = vec![
            TurnSettings {
                message_id: "u1".to_string(),
                provider: "anthropic".to_string(),
                model: "model-a".to_string(),
                reasoning_effort: None,
                mode: "regular".to_string(),
            },
            TurnSettings {
                message_id: "u3".to_string(),
                provider: "anthropic".to_string(),
                model: "model-b".to_string(),
                reasoning_effort: Some(rb_schema::model::ReasoningEffort::High),
                mode: "plan".to_string(),
            },
        ];
        record
    }

    fn texts(record: &SessionRecord) -> Vec<String> {
        record
            .messages
            .iter()
            .filter(|m| is_user_turn(m))
            .map(prompt_text)
            .collect()
    }

    #[test]
    fn turns_are_the_messages_the_person_typed() {
        let record = session();
        let turns = user_turns(&record.messages);
        let ids: Vec<&str> = turns.iter().map(|t| t.message_id.as_str()).collect();
        assert_eq!(ids, ["u1", "u2", "u3", "u4"]);
        assert_eq!(turns[0].index, 1);
        assert_eq!(turns[0].preview, "turn 1");
        assert_eq!(turns[0].prompt, "turn 1\nsecond line");
        assert_eq!(turns[3].removed_messages, 2);
        assert_eq!(turns[0].removed_messages, record.messages.len());
    }

    #[test]
    fn a_skill_turn_reads_as_the_command_that_started_it() {
        let skill = TranscriptMessage::skill_invocation("review", "src/a.rs", "expanded body");
        assert_eq!(prompt_text(&skill), "/review src/a.rs");
        let bare = TranscriptMessage::skill_invocation("review", "", "expanded body");
        assert_eq!(prompt_text(&bare), "/review");
        assert!(is_user_turn(&skill));
    }

    #[test]
    fn settings_are_noted_only_when_they_change() {
        let mut record = SessionRecord::new("anthropic", "model-a", "/work");
        note_turn_settings(&mut record, "u1", "anthropic", "model-a", "regular");
        note_turn_settings(&mut record, "u2", "anthropic", "model-a", "regular");
        assert_eq!(record.turn_settings.len(), 1);
        assert_eq!(record.turn_settings[0].message_id, "u1");

        note_turn_settings(&mut record, "u3", "anthropic", "model-a", "plan");
        note_turn_settings(&mut record, "u4", "anthropic", "model-b", "plan");
        record.reasoning_effort = Some(rb_schema::model::ReasoningEffort::Low);
        note_turn_settings(&mut record, "u5", "anthropic", "model-b", "plan");
        let anchors: Vec<&str> = record
            .turn_settings
            .iter()
            .map(|s| s.message_id.as_str())
            .collect();
        assert_eq!(anchors, ["u1", "u3", "u4", "u5"]);
        assert_eq!(
            record.turn_settings[3].reasoning_effort,
            Some(rb_schema::model::ReasoningEffort::Low)
        );
    }

    #[test]
    fn rewind_keeps_the_turns_before_the_one_named() {
        let record = session();
        let done = rewind(&record, "u3").unwrap();
        assert_eq!(
            texts(&done.record),
            ["turn 1\nsecond line", "turn 2\nsecond line"]
        );
        let ids: Vec<&str> = done.record.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(&ids[..3], ["u1", "a1", "u2"]);
        assert_eq!(
            done.removed,
            record.messages.len() - done.record.messages.len()
        );
        assert_eq!(done.record.revision, 1);
        // The tool round of turn 2 is whole.
        assert_eq!(done.record.messages[3].role, Role::Assistant);
        assert_eq!(done.record.messages[4].role, Role::Tool);
        assert_eq!(done.record.messages.len(), 6);
        // The source is not touched.
        assert_eq!(record.messages.len(), 11);
        assert_eq!(record.revision, 0);
    }

    fn with_entries(mut record: SessionRecord) -> SessionRecord {
        for at in [0, 2, 6, 7, 11] {
            record.entries.push(rb_schema::session::PluginEntry {
                plugin: "plugin:a".to_string(),
                kind: "mark".to_string(),
                at_message: at,
                data: serde_json::json!(at),
            });
        }
        record
    }

    fn entry_anchors(record: &SessionRecord) -> Vec<usize> {
        record.entries.iter().map(|e| e.at_message).collect()
    }

    /// The turn named is message 7 (index 6): six messages stay, so an entry
    /// anchored after the sixth stays and one after the seventh goes.
    #[test]
    fn rewind_cuts_the_plugin_entries_with_the_transcript() {
        let record = with_entries(session());
        let done = rewind(&record, "u3").unwrap();
        assert_eq!(done.record.messages.len(), 6);
        assert_eq!(entry_anchors(&done.record), [0, 2, 6]);
        assert_eq!(entry_anchors(&record), [0, 2, 6, 7, 11], "source untouched");
        let first = rewind(&record, "u1").unwrap();
        assert_eq!(entry_anchors(&first.record), [0]);
    }

    #[test]
    fn a_fork_takes_the_entries_its_messages_have() {
        let record = with_entries(session());
        let whole = fork(&record, None).unwrap();
        assert_eq!(entry_anchors(&whole), [0, 2, 6, 7, 11]);
        let cut = fork(&record, Some("u3")).unwrap();
        assert_eq!(entry_anchors(&cut), [0, 2, 6]);
    }

    #[test]
    fn epochs_past_the_cut_go_and_a_fork_keeps_the_prompt() {
        use rb_schema::prompt::{EpochReason, PromptEpoch};
        let mut record = session();
        record.prompt_epochs = [2, 9]
            .into_iter()
            .map(|at_message| PromptEpoch {
                at_message,
                reason: EpochReason::Compaction,
            })
            .collect();
        let done = rewind(&record, "u3").unwrap();
        let kept: Vec<usize> = done
            .record
            .prompt_epochs
            .iter()
            .map(|e| e.at_message)
            .collect();
        assert_eq!(kept, [2]);
        let copy = fork(&record, Some("u3")).unwrap();
        assert_eq!(copy.prompt_epochs.len(), 1);
        assert_eq!(copy.prompt, record.prompt);
    }

    #[test]
    fn rewind_hands_back_the_settings_of_the_last_turn_that_stays() {
        let record = session();
        // Turn 3 changed model and mode, so turns 1 and 2 ran under the first.
        let done = rewind(&record, "u3").unwrap();
        let settings = done.settings.expect("settings");
        assert_eq!(settings.model, "model-a");
        assert_eq!(settings.mode, "regular");
        assert_eq!(done.record.turn_settings.len(), 1);

        // Rewinding to turn 4 keeps turn 3's.
        let done = rewind(&record, "u4").unwrap();
        let settings = done.settings.expect("settings");
        assert_eq!(settings.model, "model-b");
        assert_eq!(settings.mode, "plan");
        assert_eq!(done.record.turn_settings.len(), 2);

        // Nothing stays before turn 1: no settings to go back to.
        let done = rewind(&record, "u1").unwrap();
        assert!(done.settings.is_none());
        assert!(done.record.messages.is_empty());
        assert!(done.record.turn_settings.is_empty());
    }

    #[test]
    fn rewind_keeps_the_spend_and_estimates_the_context_again() {
        let mut record = session();
        record.last_context_tokens = 50_000;
        record.context_breakdown = Some(rb_schema::status::ContextBreakdown {
            messages: 49_000,
            ..Default::default()
        });
        let done = rewind(&record, "u2").unwrap();
        assert_eq!(done.record.usage_total.input_tokens, 900);
        assert_eq!(done.record.cost_usd, Some(1.5));
        assert!(done.record.last_context_tokens > 0);
        assert!(done.record.last_context_tokens < 1_000);
        assert_eq!(done.record.context_breakdown, None);
    }

    #[test]
    fn rewind_refuses_a_message_that_is_not_a_turn() {
        let record = session();
        assert_eq!(rewind(&record, "a1").err(), Some(UnknownTurn));
        assert_eq!(rewind(&record, "nope").err(), Some(UnknownTurn));
        let tool = record.messages[4].id.clone();
        assert_eq!(rewind(&record, &tool).err(), Some(UnknownTurn));
    }

    #[test]
    fn rewind_answers_a_call_an_interrupted_round_left_open() {
        let mut record = session();
        // Turn 1 ended with a call nobody answered.
        record.messages.insert(
            1,
            TranscriptMessage::new(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: "open".to_string(),
                    name: "shell".to_string(),
                    input: serde_json::json!({}),
                    preview: None,
                }],
            ),
        );
        let done = rewind(&record, "u2").unwrap();
        assert!(crate::session::transcript::open_tool_calls(&done.record.messages).is_empty());
    }

    #[test]
    fn fork_copies_the_prefix_and_names_its_parent() {
        let record = session();
        let copy = fork(&record, Some("u3")).unwrap();
        assert_ne!(copy.id, record.id);
        assert_eq!(texts(&copy), ["turn 1\nsecond line", "turn 2\nsecond line"]);
        // Includes the complete tool round with the same message and call ids.
        assert_eq!(copy.messages, record.messages[..6]);
        let lineage = copy.lineage.as_ref().unwrap();
        assert_eq!(lineage.parent_session_id, "parent");
        assert_eq!(lineage.cut_before_message_id.as_deref(), Some("u3"));
        assert_eq!(copy.lineage.as_ref().unwrap().copied_turns, Some(2));
        assert_eq!(copy.model_name, "model-a");
        assert_eq!(copy.working_dir.as_deref(), Some("/work"));
        assert_eq!(copy.revision, 0);
        assert_eq!(copy.parent_id, None);
    }

    #[test]
    fn fork_repairs_an_interrupted_tool_round_in_the_copy_only() {
        let mut record = session();
        let missing = record.messages.remove(4);
        let original = record.messages.clone();
        let call_id = &record.messages[3].id;
        for invalid in [call_id, &missing.id] {
            assert_eq!(fork(&record, Some(invalid)).err(), Some(UnknownTurn));
        }
        let copy = fork(&record, Some("u3")).unwrap();
        assert_eq!(copy.messages.len(), 6);
        assert_eq!(copy.messages[4].role, Role::Tool);
        assert!(matches!(&copy.messages[4].content[..],
            [ContentBlock::ToolResult { tool_use_id, is_error: true, .. }] if tool_use_id == "call-2"));
        assert_eq!(record.messages, original);
    }

    #[test]
    fn fork_of_the_whole_conversation_copies_every_message() {
        let record = session();
        let copy = fork(&record, None).unwrap();
        assert_eq!(copy.messages.len(), record.messages.len());
        assert_eq!(copy.lineage.as_ref().unwrap().cut_before_message_id, None);
        assert_eq!(copy.lineage.as_ref().unwrap().copied_turns, Some(4));
        assert_eq!(copy.model_name, "model-b");
        assert_eq!(copy.turn_settings.len(), 2);
    }

    #[test]
    fn a_fork_starts_without_spend_monitors_or_a_parent_agent() {
        let mut record = session();
        record.monitors.push(rb_schema::session::MonitorRecord {
            id: "m".to_string(),
            command: "true".to_string(),
            status: MonitorStatus::default(),
            created_at: 1,
            finished_at: None,
        });
        let copy = fork(&record, None).unwrap();
        assert_eq!(copy.usage_total.total_tokens(), 0);
        assert_eq!(copy.cost_usd, Some(0.0));
        assert!(copy.monitors.is_empty());
    }

    #[test]
    fn a_fork_is_titled_after_its_parent() {
        let mut record = session();
        record.title = Some(SessionTitle::user("retry work"));
        assert_eq!(
            fork(&record, None).unwrap().title,
            Some(SessionTitle::user("retry work (fork)"))
        );
        record.title = None;
        assert_eq!(
            fork(&record, None).unwrap().title,
            Some(SessionTitle::auto("turn 1 second line (fork)"))
        );
    }

    #[test]
    fn fork_refuses_a_message_that_is_not_a_turn() {
        let record = session();
        for message in record.messages.iter().filter(|msg| !is_user_turn(msg)) {
            assert_eq!(fork(&record, Some(&message.id)).err(), Some(UnknownTurn));
        }
    }

    #[test]
    fn the_history_revision_differs_after_a_rewind_that_regrows_to_the_same_length() {
        let record = session();
        let before = record.history_revision();
        let mut done = rewind(&record, "u3").unwrap().record;
        assert_ne!(done.history_revision(), before);
        while done.messages.len() < record.messages.len() {
            done.messages.push(TranscriptMessage::user_text("again"));
        }
        assert_ne!(done.history_revision(), before);
    }
}
