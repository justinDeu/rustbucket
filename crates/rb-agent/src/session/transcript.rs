use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use std::collections::HashSet;

/// Result body for a tool call that was found with no result: the daemon
/// restarted while it waited for approval or while it ran, or the session
/// moved on before it was answered. Whether the tool ran is unknown by then,
/// and the wording says so.
pub const INTERRUPTED_TOOL_RESULT: &str = "Tool call interrupted: no result was recorded for it. \
     It may not have run, or may have run only in part. Check the current state before retrying.";

/// A `tool_use` block that has no `tool_result` yet.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenToolCall {
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
}

/// The tool calls `assistant` made that have no result among `answers`, the
/// messages that follow it. Clones only the calls it returns: this runs over
/// the whole transcript before every provider request, and a call's input
/// can be a whole file.
fn unanswered_calls(
    assistant: &TranscriptMessage,
    answers: &[TranscriptMessage],
) -> Vec<OpenToolCall> {
    if !assistant
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
    {
        return Vec::new();
    }
    let answered: HashSet<&str> = answers
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    assistant
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse {
                id, name, input, ..
            } if !answered.contains(id.as_str()) => Some(OpenToolCall {
                id: id.clone(),
                name: name.clone(),
                input: input.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// The tool calls of the most recent assistant message that have no result
/// yet, in the order the model made them. Empty when every call is answered
/// or there is no assistant message.
///
/// This is the set a paused or cancelled turn still owes results for: the
/// loop answers every call of an assistant message before the next one is
/// appended, so only the last one can have calls open mid-turn.
pub fn open_tool_calls(messages: &[TranscriptMessage]) -> Vec<OpenToolCall> {
    let Some(idx) = messages
        .iter()
        .rposition(|m| matches!(m.role, Role::Assistant))
    else {
        return Vec::new();
    };
    unanswered_calls(&messages[idx], &messages[idx + 1..])
}

/// Give every tool call that has no result an error result carrying `output`,
/// and return the messages that were inserted (empty when the transcript was
/// already complete).
///
/// Providers reject a request in which a `tool_use` has no `tool_result`, so
/// a transcript that lost a result (daemon restart during a pending approval,
/// crash mid-tool) must be completed before it is sent again.
///
/// A call counts as answered when a result with its id appears between its
/// assistant message and the next one. A missing result is inserted ahead of
/// the first user message in that span, because providers want every result
/// directly after its call.
pub fn answer_open_tool_calls(
    messages: &mut Vec<TranscriptMessage>,
    output: &str,
) -> Vec<TranscriptMessage> {
    let mut inserted = Vec::new();
    let mut idx = 0;
    while idx < messages.len() {
        if !matches!(messages[idx].role, Role::Assistant) {
            idx += 1;
            continue;
        }
        // The span this assistant message's results live in: everything up
        // to the next assistant message.
        let span_end = messages[idx + 1..]
            .iter()
            .position(|m| matches!(m.role, Role::Assistant))
            .map_or(messages.len(), |offset| idx + 1 + offset);
        let missing = unanswered_calls(&messages[idx], &messages[idx + 1..span_end]);
        if missing.is_empty() {
            idx = span_end;
            continue;
        }
        let insert_at = messages[idx + 1..span_end]
            .iter()
            .position(|m| matches!(m.role, Role::User))
            .map_or(span_end, |offset| idx + 1 + offset);

        let added = missing.len();
        for (n, call) in missing.into_iter().enumerate() {
            let message = TranscriptMessage::new(
                Role::Tool,
                vec![ContentBlock::ToolResult {
                    tool_use_id: call.id,
                    output: output.to_string(),
                    is_error: true,
                    tool_name: Some(call.name),
                    input: Some(call.input),
                    display: None,
                    modified_by: Vec::new(),
                    cleared_at: None,
                    images: Vec::new(),
                }],
            );
            messages.insert(insert_at + n, message.clone());
            inserted.push(message);
        }
        idx = span_end + added;
    }
    inserted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(calls: &[&str]) -> TranscriptMessage {
        let mut content = vec![ContentBlock::Text {
            text: "working".to_string(),
        }];
        content.extend(calls.iter().map(|id| ContentBlock::ToolUse {
            id: id.to_string(),
            name: "shell".to_string(),
            input: serde_json::json!({ "command": format!("run {id}") }),
            preview: None,
        }));
        TranscriptMessage::new(Role::Assistant, content)
    }

    fn result(id: &str) -> TranscriptMessage {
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
        )
    }

    /// Every result's position, as `(message index, tool_use_id, is_error)`.
    fn results(messages: &[TranscriptMessage]) -> Vec<(usize, String, bool)> {
        messages
            .iter()
            .enumerate()
            .flat_map(|(idx, m)| {
                m.content.iter().filter_map(move |b| match b {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        is_error,
                        ..
                    } => Some((idx, tool_use_id.clone(), *is_error)),
                    _ => None,
                })
            })
            .collect()
    }

    #[test]
    fn complete_transcript_is_left_alone() {
        let mut messages = vec![
            TranscriptMessage::user_text("go"),
            assistant(&["a", "b"]),
            result("a"),
            result("b"),
            TranscriptMessage::assistant_text("done"),
        ];
        let inserted = answer_open_tool_calls(&mut messages, INTERRUPTED_TOOL_RESULT);
        assert!(inserted.is_empty());
        assert_eq!(messages.len(), 5);
        assert!(open_tool_calls(&messages).is_empty());
    }

    #[test]
    fn trailing_orphans_get_results_at_the_end() {
        // Crash mid-batch: `a` finished, `b` never did.
        let mut messages = vec![
            TranscriptMessage::user_text("go"),
            assistant(&["a", "b"]),
            result("a"),
        ];
        assert_eq!(
            open_tool_calls(&messages)
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b"]
        );

        let inserted = answer_open_tool_calls(&mut messages, INTERRUPTED_TOOL_RESULT);

        assert_eq!(inserted.len(), 1);
        assert_eq!(
            results(&messages),
            vec![(2, "a".to_string(), false), (3, "b".to_string(), true)]
        );
        match &messages[3].content[0] {
            ContentBlock::ToolResult {
                output,
                tool_name,
                input,
                ..
            } => {
                assert_eq!(output, INTERRUPTED_TOOL_RESULT);
                assert_eq!(tool_name.as_deref(), Some("shell"));
                assert_eq!(
                    input.as_ref(),
                    Some(&serde_json::json!({ "command": "run b" }))
                );
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
        assert!(open_tool_calls(&messages).is_empty());
    }

    #[test]
    fn orphan_before_a_user_message_is_answered_ahead_of_it() {
        // Restart during a pending approval, then the user typed again: the
        // result must sit between the call and the new user message.
        let mut messages = vec![
            TranscriptMessage::user_text("go"),
            assistant(&["a"]),
            TranscriptMessage::system_text("note"),
            TranscriptMessage::user_text("still there?"),
        ];

        let inserted = answer_open_tool_calls(&mut messages, INTERRUPTED_TOOL_RESULT);

        assert_eq!(inserted.len(), 1);
        assert_eq!(results(&messages), vec![(3, "a".to_string(), true)]);
        assert!(matches!(messages[4].role, Role::User));
    }

    #[test]
    fn orphans_in_the_middle_of_history_are_answered_in_place() {
        let mut messages = vec![
            TranscriptMessage::user_text("one"),
            assistant(&["a"]),
            TranscriptMessage::user_text("two"),
            assistant(&["b", "c"]),
            result("c"),
            TranscriptMessage::user_text("three"),
            TranscriptMessage::assistant_text("done"),
        ];

        let inserted = answer_open_tool_calls(&mut messages, INTERRUPTED_TOOL_RESULT);

        assert_eq!(inserted.len(), 2);
        assert_eq!(
            results(&messages),
            vec![
                (2, "a".to_string(), true),
                (5, "c".to_string(), false),
                (6, "b".to_string(), true),
            ]
        );
        // Each result still precedes the user message that followed its call.
        assert!(matches!(messages[3].role, Role::User));
        assert!(matches!(messages[7].role, Role::User));
        // A second pass finds nothing left to do.
        assert!(answer_open_tool_calls(&mut messages, INTERRUPTED_TOOL_RESULT).is_empty());
    }

    #[test]
    fn a_result_after_an_interleaved_user_message_still_counts() {
        // An older daemon could record a result after a user message that
        // arrived while the approval was pending. That call is answered; a
        // second result for it would be a duplicate.
        let mut messages = vec![
            assistant(&["a"]),
            TranscriptMessage::user_text("queued"),
            result("a"),
        ];
        let inserted = answer_open_tool_calls(&mut messages, INTERRUPTED_TOOL_RESULT);
        assert!(inserted.is_empty());
        assert_eq!(messages.len(), 3);
    }

    #[test]
    fn a_reused_id_in_a_later_turn_does_not_answer_an_earlier_call() {
        // Some backends number calls per response (`call_0`, `call_1`, ...).
        let mut messages = vec![
            assistant(&["call_0"]),
            TranscriptMessage::user_text("again"),
            assistant(&["call_0"]),
            result("call_0"),
        ];
        let inserted = answer_open_tool_calls(&mut messages, INTERRUPTED_TOOL_RESULT);
        assert_eq!(inserted.len(), 1);
        assert_eq!(
            results(&messages),
            vec![
                (1, "call_0".to_string(), true),
                (4, "call_0".to_string(), false)
            ]
        );
    }

    #[test]
    fn open_tool_calls_only_looks_at_the_last_assistant_message() {
        let messages = vec![
            assistant(&["old"]),
            TranscriptMessage::user_text("next"),
            assistant(&["x", "y", "z"]),
            result("y"),
        ];
        let open: Vec<String> = open_tool_calls(&messages)
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(open, vec!["x".to_string(), "z".to_string()]);
        assert!(open_tool_calls(&[]).is_empty());
    }
}
