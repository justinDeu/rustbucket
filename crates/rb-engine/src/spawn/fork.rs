//! The transcript a fork child starts from: the parent's messages up to and
//! including the assistant message that holds the spawn call, then a
//! directive that names the task.
//!
//! The inherited messages replay the parent's prefix, so the provider's
//! cache holds everything up to the directive. A tool message answers
//! every tool call the assistant message made: the
//! fork's own spawn call with the task, the other spawn calls of the same
//! message with a word that says they went to another fork, and every other
//! call with a word that says it never ran here. A provider requires a
//! result for every `tool_use`, and a missing one would fail the child's
//! first request.

use anyhow::{Result, anyhow};
use rb_agent::agents::spawn::SPAWN_TOOL_NAME;
use rb_schema::session::SessionRecord;
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};

/// A tool call of the assistant message a fork cut at, and whether it is
/// the spawn that started this fork.
struct OpenCall<'a> {
    id: &'a str,
    name: &'a str,
    is_fork_call: bool,
}

/// The messages a fork child starts from.
///
/// `parent_tool_use_id` names the spawn call, so the copy ends at the
/// assistant message that holds it. `None` (a script started the fork)
/// takes the transcript as it stands; when its last assistant message left
/// calls open, the directive answers them.
pub fn inherited_messages(
    record: &SessionRecord,
    task: &str,
    parent_tool_use_id: Option<&str>,
) -> Result<Vec<TranscriptMessage>> {
    if record.messages.is_empty() {
        return Err(anyhow!(
            "the parent session's transcript is empty, so a fork has nothing to continue"
        ));
    }
    let cut = match parent_tool_use_id {
        Some(id) => find_call_site(&record.messages, id)?,
        None => record.messages.len() - 1,
    };
    let mut messages = record.messages[..=cut].to_vec();
    let open = open_calls(&messages, parent_tool_use_id);
    let directive = format!(
        "You are a fork of the session above, a session of your own on a side \
         task. You are not the one the user talks to: do not wait for input. \
         Your task: {task}\n\nReply with your result. Do not repeat the work \
         above."
    );
    if !open.is_empty() {
        messages.push(answer_calls(&directive, &open));
    }
    // Script launches have no tool call to carry the task. Even if the
    // script ran during an open round, give it a directive of its own.
    if parent_tool_use_id.is_none() {
        messages.push(TranscriptMessage::user_text(directive));
    }
    Ok(messages)
}

/// Where the message holding `tool_use_id` sits, so the fork copies up to
/// and including it. The saved transcript holds the assistant message
/// before the tool call runs, so a spawn always finds its own call.
fn find_call_site(messages: &[TranscriptMessage], tool_use_id: &str) -> Result<usize> {
    messages
        .iter()
        .rposition(|message| {
            message.role == Role::Assistant
                && message.content.iter().any(
                    |block| matches!(block, ContentBlock::ToolUse { id, .. } if id == tool_use_id),
                )
        })
        .ok_or_else(|| {
            anyhow!(
                "the parent's transcript does not hold tool call {tool_use_id}, so the \
                 fork cannot find where to continue it"
            )
        })
}

/// The tool calls of the last assistant message that no result in the
/// copied prefix answers. An assistant message's results come after it, so
/// for a cut at an assistant message that is every call it made. A cut at
/// the transcript's end (a script started the fork) may follow a settled
/// round: a call its messages already answer is not answered again.
fn open_calls<'a>(messages: &'a [TranscriptMessage], fork_call: Option<&str>) -> Vec<OpenCall<'a>> {
    let Some(last_assistant) = messages
        .iter()
        .rposition(|message| message.role == Role::Assistant)
    else {
        return Vec::new();
    };
    let answered: Vec<&str> = messages[last_assistant + 1..]
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    messages[last_assistant]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } if !answered.contains(&id.as_str()) => {
                Some(OpenCall {
                    id,
                    name,
                    is_fork_call: fork_call == Some(id.as_str()),
                })
            }
            _ => None,
        })
        .collect()
}

/// Only the tool role carries results on every provider's wire. The
/// subagent note rides here so the system prompt stays the parent's.
fn answer_calls(directive: &str, open: &[OpenCall<'_>]) -> TranscriptMessage {
    let content = open
        .iter()
        .map(|call| ContentBlock::ToolResult {
            tool_use_id: call.id.to_string(),
            output: if call.is_fork_call {
                directive.to_string()
            } else if call.name == SPAWN_TOOL_NAME {
                "Started in another fork.".to_string()
            } else {
                "Not run in this fork.".to_string()
            },
            is_error: false,
            tool_name: None,
            input: None,
            display: None,
            images: Vec::new(),
            cleared_at: None,
            modified_by: Vec::new(),
        })
        .collect();
    TranscriptMessage::new(Role::Tool, content)
}

/// The line a client sees in place of the inherited messages: the fork's
/// observed transcript starts at the directive.
pub fn inherited_marker(count: usize) -> TranscriptMessage {
    TranscriptMessage::system_text(format!(
        "inherited {count} messages from the parent session"
    ))
}

/// The image hashes the inherited messages name, so the child's blob store
/// holds what its history reads.
pub fn image_hashes(messages: &[TranscriptMessage]) -> Vec<String> {
    let mut hashes = Vec::new();
    for message in messages {
        for block in &message.content {
            if let ContentBlock::Image(image) = block
                && !hashes.contains(&image.hash)
            {
                hashes.push(image.hash.clone());
            }
        }
    }
    hashes
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::transcript::ImageRef;

    fn user(text: &str) -> TranscriptMessage {
        TranscriptMessage::user_text(text)
    }

    fn assistant_with_calls(calls: &[(&str, &str)]) -> TranscriptMessage {
        let content = calls
            .iter()
            .map(|(id, name)| ContentBlock::ToolUse {
                id: id.to_string(),
                name: name.to_string(),
                input: serde_json::Value::Null,
                preview: None,
            })
            .collect();
        TranscriptMessage::new(Role::Assistant, content)
    }

    fn record_of(messages: Vec<TranscriptMessage>) -> SessionRecord {
        let mut record = SessionRecord::new("p", "m", "/w");
        record.messages = messages;
        record
    }

    #[test]
    fn a_fork_takes_the_parent_up_to_its_spawn_call() {
        let record = record_of(vec![
            user("hello"),
            assistant_with_calls(&[("t1", "grep")]),
            user("results"),
            assistant_with_calls(&[("t2", "spawn"), ("t3", "read_file")]),
            user("later work the fork does not see"),
        ]);
        let messages = inherited_messages(&record, "side task", Some("t2")).expect("the cut");
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[3].role, Role::Assistant);
    }

    #[test]
    fn every_tool_use_of_the_cut_message_gets_its_own_result() {
        let record = record_of(vec![
            user("hello"),
            assistant_with_calls(&[("t2", "spawn"), ("t3", "spawn"), ("t4", "read_file")]),
        ]);
        let messages = inherited_messages(&record, "side", Some("t2")).expect("the cut");
        let directive = messages.last().expect("the directive");
        assert_eq!(directive.role, Role::Tool);
        let outputs: Vec<&str> = directive
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::ToolResult { output, .. } => output.as_str(),
                other => panic!("a tool result, not {other:?}"),
            })
            .collect();
        assert_eq!(outputs.len(), 3);
        assert!(outputs[0].contains("Your task: side"), "{}", outputs[0]);
        assert_eq!(outputs[1], "Started in another fork.");
        assert_eq!(outputs[2], "Not run in this fork.");
    }

    #[test]
    fn a_fork_without_a_call_site_takes_the_whole_transcript() {
        let record = record_of(vec![user("hello"), user("hi again")]);
        let messages = inherited_messages(&record, "side", None).expect("the cut");
        let last = messages.last().expect("the directive");
        assert_eq!(last.role, Role::User);
        assert!(matches!(last.content[0], ContentBlock::Text { .. }));
        assert_eq!(messages.len(), 3);
    }

    #[test]
    fn a_fork_of_an_open_round_answers_the_open_calls() {
        let record = record_of(vec![
            user("hello"),
            assistant_with_calls(&[("t1", "shell"), ("t2", "grep")]),
        ]);
        let messages = inherited_messages(&record, "side", None).expect("the cut");
        assert_eq!(messages[2].role, Role::Tool);
        assert_eq!(messages[2].content.len(), 2);
        assert_eq!(messages[3].role, Role::User);
        assert!(
            matches!(&messages[3].content[0], ContentBlock::Text { text } if text.contains("Your task: side"))
        );
    }

    #[test]
    fn a_settled_round_is_not_answered_twice() {
        // A script fork of an idle session copies a transcript whose last
        // round already has its results.
        let mut results = user("");
        results.content = vec![ContentBlock::ToolResult {
            tool_use_id: "t1".to_string(),
            output: "done".to_string(),
            is_error: false,
            tool_name: None,
            input: None,
            display: None,
            images: Vec::new(),
            cleared_at: None,
            modified_by: Vec::new(),
        }];
        let record = record_of(vec![
            user("hello"),
            assistant_with_calls(&[("t1", "shell")]),
            results,
        ]);
        let messages = inherited_messages(&record, "side", None).expect("the cut");
        let directive = messages.last().expect("the directive");
        assert!(
            matches!(directive.content[0], ContentBlock::Text { .. }),
            "the directive is a plain user message, not another result"
        );
    }

    #[test]
    fn a_missing_call_site_refuses_the_fork() {
        let record = record_of(vec![user("hello")]);
        assert!(inherited_messages(&record, "side", Some("nope")).is_err());
    }

    #[test]
    fn an_empty_parent_refuses_the_fork() {
        let record = record_of(vec![]);
        assert!(inherited_messages(&record, "side", None).is_err());
    }

    #[test]
    fn inherited_images_are_collected() {
        let mut message = user("look");
        message.content.push(ContentBlock::Image(ImageRef {
            hash: "abc".to_string(),
            media_type: "image/png".to_string(),
            bytes: 10,
            width: 1,
            height: 1,
            name: None,
            original: None,
        }));
        assert_eq!(image_hashes(&[message]), ["abc"]);
    }
}
