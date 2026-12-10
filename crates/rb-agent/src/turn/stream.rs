//! One provider stream turned into content blocks, and what becomes of them:
//! the reply saved with its usage, or the part that arrived before a cancel.

use super::malformed::truncate_malformed_args;
use super::options::EventSink;
use super::record::append_cancel_notice;
use crate::hooks::{notify_added, notify_usage};
use crate::session::SessionLog;
use crate::session::SessionRecord;
use anyhow::Result;
use futures_util::StreamExt;
use rb_providers::{ProviderEvent, ProviderEventStream, StopReason, Usage};
use rb_schema::event::TurnEvent;
use rb_schema::hook::TurnErrorCtx;
use rb_schema::status::ContextBreakdown;
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use rb_tools::scope::{ScopeRoots, scope_needs};
use rb_tools::{ToolContext, ToolSet, ToolState};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// What one provider stream produced. A stream ends at `MessageStop`, at its
/// end, at an error (`error`) or at a cancel (`cancelled`); the buffers hold
/// what had not been flushed into `blocks` by then.
pub(super) struct Streamed {
    pub(super) blocks: Vec<ContentBlock>,
    /// Tool calls whose arguments were still arriving, by id.
    pub(super) pending: HashMap<String, (String, String)>,
    pub(super) text_buf: String,
    pub(super) thinking_buf: String,
    pub(super) stop_reason: StopReason,
    pub(super) usage: Option<Usage>,
    pub(super) cancelled: bool,
    pub(super) error: Option<anyhow::Error>,
}

/// Read `stream` to its end, forwarding every event to `sink` and building
/// the reply's blocks. A tool call's preview is computed as its arguments
/// complete. The stream is dropped before this returns.
#[allow(clippy::too_many_arguments)]
pub(super) async fn read_stream(
    mut stream: ProviderEventStream,
    cancel_token: &Option<CancellationToken>,
    sink: &EventSink,
    tools: &ToolSet,
    cwd: &Path,
    scope: &ScopeRoots,
    state: &ToolState,
    preview_named_paths: bool,
    (session_id, turn_id): (&str, &str),
) -> Streamed {
    let mut blocks: Vec<ContentBlock> = Vec::new();
    let mut pending: HashMap<String, (String, String)> = HashMap::new();
    let mut text_buf = String::new();
    let mut thinking_buf = String::new();
    let mut final_stop_reason = StopReason::EndTurn;
    let mut final_usage: Option<Usage> = None;
    let mut cancelled_during_stream = false;
    let mut stream_error: Option<anyhow::Error> = None;

    loop {
        // Select between the next provider event and the cancel
        // signal. Cancelling here is safe: nothing has been
        // persisted yet, so dropping the stream and bailing leaves
        // no orphan tool_use blocks on disk.
        let event_result = match cancel_token.as_ref() {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    cancelled_during_stream = true;
                    break;
                }
                next = stream.next() => match next {
                    Some(r) => r,
                    None => break,
                },
            },
            None => match stream.next().await {
                Some(r) => r,
                None => break,
            },
        };
        let event = match event_result {
            Ok(event) => event,
            Err(err) => {
                stream_error = Some(err);
                break;
            }
        };
        match event {
            ProviderEvent::MessageStart => {
                sink.send(TurnEvent::AssistantMessageStart);
            }
            ProviderEvent::Retry {
                attempt,
                max_retries,
                delay,
                reason,
                cause,
                status,
            } => {
                // Display only: attached clients show the wait while it
                // lasts, so a late reply has a visible cause. Not part of
                // the session, and never sent to the model.
                let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                sink.send(TurnEvent::ProviderRetry {
                    attempt,
                    max_retries,
                    cause,
                    status,
                    reason: reason.clone(),
                    delay_ms,
                    retry_at: rb_schema::time::unix_ms_now().saturating_add(delay_ms),
                });
                sink.hooks()
                    .turn_error(&TurnErrorCtx {
                        session_id: session_id.to_string(),
                        turn_id: turn_id.to_string(),
                        code: "retry".to_string(),
                        message: reason.clone(),
                        retryable: true,
                        attempt,
                    })
                    .await;
            }
            ProviderEvent::TextDelta { text } => {
                flush_thinking(&mut blocks, &mut thinking_buf);
                text_buf.push_str(&text);
                sink.send(TurnEvent::AssistantTextDelta { text });
            }
            ProviderEvent::ThinkingDelta { text } => {
                flush_text(&mut blocks, &mut text_buf);
                thinking_buf.push_str(&text);
                sink.send(TurnEvent::AssistantThinkingDelta { text });
            }
            ProviderEvent::ThinkingDone {
                text,
                signature,
                replay,
            } => {
                // The provider hands over the finished block, its full
                // text included, so the streamed copy is dropped rather
                // than stored twice. Blocks keep the order they arrived
                // in: the API checks that order when they go back.
                flush_text(&mut blocks, &mut text_buf);
                thinking_buf.clear();
                blocks.push(ContentBlock::Thinking {
                    text,
                    signature,
                    replay,
                });
            }
            ProviderEvent::ToolUseStart { id, name } => {
                flush_text(&mut blocks, &mut text_buf);
                flush_thinking(&mut blocks, &mut thinking_buf);
                pending.insert(id.clone(), (name.clone(), String::new()));
                sink.send(TurnEvent::AssistantToolUseStart { id, name });
            }
            ProviderEvent::ToolUseDelta { id, partial_json } => {
                if let Some(entry) = pending.get_mut(&id) {
                    entry.1.push_str(&partial_json);
                }
                sink.send(TurnEvent::AssistantToolUseDelta { id, partial_json });
            }
            ProviderEvent::ToolUseStop { id } => {
                if let Some((name, args_buf)) = pending.remove(&id) {
                    let mut parsed: serde_json::Value = if args_buf.trim().is_empty() {
                        serde_json::Value::Object(serde_json::Map::new())
                    } else {
                        serde_json::from_str(&args_buf).unwrap_or_else(|err| {
                            tracing::warn!(
                                error = %err,
                                "tool args were not valid JSON (likely truncated at the \
                                 output token limit); recording as malformed"
                            );
                            // The raw buffer is unparseable and can be huge
                            // (a truncated multi-KB edit). Keep only a short
                            // marker; the dispatch loop converts any
                            // non-object input into a recoverable tool error.
                            serde_json::Value::String(truncate_malformed_args(&args_buf))
                        })
                    };
                    // A tool that takes an alias for a parameter renames it
                    // before anything reads the call, so the permission
                    // layer, the preview and the transcript agree.
                    if let Some(tool) = tools.get(&name) {
                        tool.normalize_input(&mut parsed);
                    }
                    // Compute a read-only preview now so the
                    // transcript can show e.g. an edit_file diff
                    // before the approval prompt fires. Falls back
                    // to None for tools that don't implement
                    // `preview` (default impl) or for any input
                    // that would error — we don't surface partial
                    // previews to the user.
                    //
                    // The preview only reads the file to show the user
                    // what the call would change, so it may look into
                    // the directories the call names outside the
                    // workspace. Without that the card for such a call
                    // would carry no diff, when the user most needs one.
                    let preview = tools.get(&name).and_then(|tool| {
                        let named: Vec<PathBuf> =
                            scope_needs(tool.descriptor(), &parsed, cwd, scope)
                                .into_iter()
                                .filter(|_| preview_named_paths)
                                .map(|need| need.dir)
                                .collect();
                        tool.preview_with_context(
                            &parsed,
                            &ToolContext {
                                roots: scope.with_extra(&named, &named),
                                state: state.clone(),
                                ..ToolContext::new(cwd)
                            },
                        )
                    });
                    blocks.push(ContentBlock::ToolUse {
                        id: id.clone(),
                        name,
                        input: parsed,
                        preview,
                    });
                }
                sink.send(TurnEvent::AssistantToolUseStop { id });
            }
            ProviderEvent::MessageStop { stop_reason, usage } => {
                final_stop_reason = stop_reason;
                final_usage = usage;
                break;
            }
        }
    }

    // Drop the stream eagerly so the upstream HTTP connection
    // closes; otherwise a cancelled turn would keep the SSE
    // socket open until the model finished generating.
    drop(stream);

    Streamed {
        blocks,
        pending,
        text_buf,
        thinking_buf,
        stop_reason: final_stop_reason,
        usage: final_usage,
        cancelled: cancelled_during_stream,
        error: stream_error,
    }
}

/// Cancelled mid-stream: save the content that completed before the cancel
/// landed so the user can read it, and mark the cut.
/// Incomplete tool_use blocks (in `pending`) are dropped — their JSON is
/// half-parsed and they can't be matched with tool_results.
pub(super) async fn save_cancelled_reply(
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: &EventSink,
    mut blocks: Vec<ContentBlock>,
    mut text_buf: String,
    mut thinking_buf: String,
) -> Result<()> {
    flush_text(&mut blocks, &mut text_buf);
    flush_thinking(&mut blocks, &mut thinking_buf);
    if !blocks.is_empty() {
        let partial = TranscriptMessage::new(Role::Assistant, blocks);
        session.messages.push(partial.clone());
        session.touch();
        store.save(session).await?;
        sink.send(TurnEvent::AssistantMessageFinished {
            message: partial.clone(),
        });
        notify_added(sink.hooks(), session, &partial).await;
    }
    append_cancel_notice(session, store, sink).await?;
    Ok(())
}

/// Save the finished reply as the assistant message, book its usage and
/// cost against the session, and announce both. `breakdown` is where the
/// tokens of the request this reply answers went. Returns the reply's
/// blocks.
#[allow(clippy::too_many_arguments)]
pub(super) async fn record_reply(
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: &EventSink,
    mut blocks: Vec<ContentBlock>,
    mut text_buf: String,
    mut thinking_buf: String,
    final_usage: Option<Usage>,
    model: &super::ModelParams,
    context_window: Option<u32>,
    breakdown: Option<ContextBreakdown>,
) -> Result<Vec<ContentBlock>> {
    flush_text(&mut blocks, &mut text_buf);
    flush_thinking(&mut blocks, &mut thinking_buf);

    let assistant_message = TranscriptMessage::new(Role::Assistant, blocks.clone());
    session.messages.push(assistant_message.clone());

    let turn_usage = final_usage.unwrap_or_default();
    let spend = session.book_response(&model.provider, &model.model, &model.pricing, &turn_usage);
    session.context_breakdown = breakdown.clone();
    // A response without usage (some providers send none) keeps the
    // previous figure rather than resetting the meter to zero.
    if turn_usage.input_tokens > 0 {
        session.last_context_tokens = turn_usage.context_tokens();
    }
    session.touch();
    store.save(session).await?;

    sink.send(TurnEvent::AssistantMessageFinished {
        message: assistant_message.clone(),
    });
    notify_added(sink.hooks(), session, &assistant_message).await;
    sink.send(TurnEvent::UsageUpdated {
        turn: turn_usage.clone(),
        session_total: session.usage_total.clone(),
        last_context_tokens: session.last_context_tokens,
        session_cost: session.cost_usd,
        breakdown,
        spend: Some(spend),
    });
    notify_usage(sink.hooks(), session, turn_usage, context_window).await;

    Ok(blocks)
}

/// Move streamed text into `blocks` as a finished text block.
pub(super) fn flush_text(blocks: &mut Vec<ContentBlock>, text_buf: &mut String) {
    if !text_buf.is_empty() {
        blocks.push(ContentBlock::Text {
            text: std::mem::take(text_buf),
        });
    }
}

/// Move streamed reasoning that no `ThinkingDone` claimed into `blocks`.
/// It carries nothing a provider could verify, so it is kept for the reader
/// and never sent back as the provider's own reasoning.
pub(super) fn flush_thinking(blocks: &mut Vec<ContentBlock>, thinking_buf: &mut String) {
    if !thinking_buf.is_empty() {
        blocks.push(ContentBlock::Thinking {
            text: std::mem::take(thinking_buf),
            signature: None,
            replay: None,
        });
    }
}
