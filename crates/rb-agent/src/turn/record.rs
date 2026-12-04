//! What the loop writes into the transcript besides a tool's own result:
//! answers for calls that never ran, the cancel mark, a reply cut off by a
//! failed stream, and the errors of calls refused before they ran.

use super::options::EventSink;
use super::stream::{flush_text, flush_thinking};
use crate::executor::record_tool_outcome;
use crate::hooks::notify_added;
use crate::session::SessionLog;
use crate::session::SessionRecord;
use crate::session::transcript::answer_open_tool_calls;
use anyhow::Result;
use rb_providers::ProviderError;
use rb_schema::event::TurnEvent;
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};

/// Message recorded as the tool_result body for any tool_use block the
/// loop discarded because the user cancelled the turn before it ran.
/// Kept short so it doesn't dwarf real output in the transcript.
const CANCELLED_TOOL_RESULT: &str = "Tool call cancelled: user cancelled the turn.";

/// Give every tool call that has no result an error result carrying
/// `output`, then persist the session and announce the new messages. A no-op
/// on a transcript where every call is answered.
///
/// Two callers, one invariant: no `tool_use` reaches a provider without a
/// `tool_result`. The cancel path answers the calls a cancelled batch never
/// ran; the pre-request check answers calls orphaned before this turn.
pub(super) async fn answer_open_calls(
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: &EventSink,
    output: &str,
) -> Result<()> {
    let inserted = answer_open_tool_calls(&mut session.messages, output);
    if inserted.is_empty() {
        return Ok(());
    }
    tracing::info!(
        session_id = %session.id,
        count = inserted.len(),
        output,
        "answered tool calls that had no result"
    );
    session.touch();
    store.save(session).await?;
    for message in inserted {
        sink.send(TurnEvent::MessageAdded {
            message: message.clone(),
        });
        notify_added(sink.hooks(), session, &message).await;
    }
    Ok(())
}

/// End a turn the user cancelled once tool calls were on the table: answer
/// every call that did not get to run and mark the cut in the transcript.
/// Leaves the persisted session valid for the next request.
pub(super) async fn finish_cancelled_turn(
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: &EventSink,
) -> Result<()> {
    answer_open_calls(session, store, sink, CANCELLED_TOOL_RESULT).await?;
    append_cancel_notice(session, store, sink).await?;
    Ok(())
}

/// Append a display-only system message marking the cancel point.
/// `Role::System` is filtered when building provider requests, so this
/// never reaches the LLM — it exists solely so the TUI shows where the
/// turn was cut short.
pub(super) async fn append_cancel_notice(
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: &EventSink,
) -> Result<()> {
    let notice = TranscriptMessage::system_text("Turn cancelled by user.");
    session.messages.push(notice.clone());
    session.touch();
    store.save(session).await?;
    sink.send(TurnEvent::MessageAdded {
        message: notice.clone(),
    });
    notify_added(sink.hooks(), session, &notice).await;
    Ok(())
}

/// Extend a provider failure that cut a reply off part-way with what
/// happened to the reply. The message is flat (not an `anyhow` context) so
/// both `{}` and `{:#}` renderings carry the cause, and the error keeps its
/// kind for callers that inspect it.
pub(super) fn interrupted_reply_error(err: anyhow::Error) -> anyhow::Error {
    let cause = format!("{err:#}");
    let cause = cause.trim_end();
    let stop = if cause.ends_with('.') { "" } else { "." };
    let message = format!(
        "{cause}{stop} The reply was cut off. The part that arrived was kept. \
         Send a message to continue."
    );
    match err.downcast::<ProviderError>() {
        Ok(typed) => ProviderError { message, ..typed }.into(),
        Err(_) => anyhow::anyhow!(message),
    }
}

/// The transcript line shown while a failed request waits to be sent again.
pub(super) fn retry_notice(
    reason: &str,
    delay: std::time::Duration,
    attempt: u32,
    max_retries: u32,
) -> String {
    let reason = reason.trim_end_matches('.');
    format!(
        "note: {reason}. Retrying in {} (retry {attempt} of {max_retries}).",
        rb_providers::retry::format_wait(delay)
    )
}

/// Record what arrived of a reply whose stream then failed, as an assistant
/// message. Returns whether anything was kept.
///
/// Text and reasoning are kept. Tool calls are dropped, the completed ones
/// too: the model never finished choosing the batch, nothing ran, and a
/// `tool_use` left in the transcript without a `tool_result` would make
/// every later request invalid.
pub(super) async fn save_interrupted_reply(
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: &EventSink,
    mut blocks: Vec<ContentBlock>,
    mut text_buf: String,
    mut thinking_buf: String,
) -> Result<bool> {
    blocks.retain(|block| !matches!(block, ContentBlock::ToolUse { .. }));
    flush_text(&mut blocks, &mut text_buf);
    flush_thinking(&mut blocks, &mut thinking_buf);
    if blocks.is_empty() {
        return Ok(false);
    }
    let partial = TranscriptMessage::new(Role::Assistant, blocks);
    session.messages.push(partial.clone());
    session.touch();
    store.save(session).await?;
    sink.send(TurnEvent::AssistantMessageFinished {
        message: partial.clone(),
    });
    notify_added(sink.hooks(), session, &partial).await;
    Ok(true)
}

pub(super) async fn record_tool_error(
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: &EventSink,
    tool_use_id: &str,
    tool_name: &str,
    input: &serde_json::Value,
    error: String,
) -> Result<()> {
    record_tool_outcome(
        session,
        store,
        sink,
        tool_use_id,
        tool_name,
        input,
        error,
        true,
    )
    .await
}
