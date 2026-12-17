//! Context compaction: summarize the older part of a conversation so a long
//! session keeps fitting the model's context window.
//!
//! The session keeps its whole history on disk. A compaction appends one
//! display-only `Role::System` message carrying a [`ContentBlock::Compaction`]
//! boundary: the summary and the id of the oldest message kept verbatim. The
//! provider-facing history is rebuilt from the latest boundary on every
//! request ([`provider_messages`]): the summary as one user message, then the
//! kept messages. Reloading a session therefore reproduces the same request.
//!
//! A compaction runs in three cases: the user asks (`/compact`), the context
//! nears the window before a request ([`CompactionSettings::should_compact`]),
//! or the provider rejects a request as too long. An automatic one tries a
//! cheaper stage first: it clears old tool outputs and summarizes only when
//! that does not free enough ([`plan_clear`]). A cleared output stays in the
//! transcript as the tool wrote it. A display-only `OutputsCleared` marker
//! names it, and [`provider_messages`] sends the result with `cleared_at`
//! set so every driver puts a placeholder in its place. When a summary is
//! needed:
//!
//! 1. A cut point is chosen that keeps the most recent messages within a
//!    token budget and never separates a tool call from its result.
//! 2. Everything before it is serialized to text, with large tool outputs
//!    replaced by a one-line placeholder. This pruning happens only here: an
//!    ordinary request sends an output whole or, once stage one cleared it,
//!    as the placeholder, never in between.
//! 3. A summary request goes to the session's provider, using the compaction
//!    prompt (`compact.md`, or the user's `COMPACT.md`).

use crate::hooks::{notify_added, notify_usage};
use crate::images::image_tokens;
use crate::session::SessionLog;
use crate::session::SessionRecord;
use crate::turn::EventSink;
use crate::turn::stop_reason_label;
use anyhow::Result;
use futures_util::StreamExt;
use rb_providers::error::is_context_overflow;
use rb_providers::model_text::{self, CLEARED_OUTPUT};
use rb_providers::{
    OutputLimit, Provider, ProviderEvent, ProviderMessage, ProviderRequest, ReasoningEffort,
    ReasoningReplay, StopReason, SystemBlock, Usage,
};
use rb_schema::config_compaction as config;
use rb_schema::event::TurnEvent;
use rb_schema::hook::{CompactAfterCtx, CompactCtx, CompactDirective};
use rb_schema::status::{ContextBreakdown, MessageTokens};
use rb_schema::transcript::CompactionTrigger;
use rb_schema::transcript::{ContentBlock, ImageRef, Role, TranscriptMessage, now_unix};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use tokio_util::sync::CancellationToken;

/// Tool output longer than this (in chars) is replaced by a placeholder in
/// the text the summarizer reads. About a thousand tokens: enough for an
/// error message or a short listing, too little for a whole file. The default
/// of `rb.opt.compaction.prune_output_chars`.
pub const PRUNE_OUTPUT_CHARS: usize = config::PRUNE_OUTPUT_CHARS.default_usize();

/// The limits compaction works to: the defaults are the numbers it ran with
/// before `rb.opt.compaction` could set them. [`CompactionLimits::from_options`]
/// clamps every one into the range the option accepts, so the rest of this
/// module can use them without checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionLimits {
    /// Tool output longer than this (chars) is replaced by a placeholder in
    /// the summarizer's input. Other long text is cut at it.
    pub prune_output_chars: usize,
    /// Tool call arguments longer than this are cut in the summarizer's
    /// input. An edit's arguments say what changed; their tail rarely adds
    /// to that.
    pub tool_input_chars: usize,
    /// Longest stretch of the newest user message carried verbatim when a
    /// compaction runs inside a tool round.
    pub latest_request_chars: usize,
    /// Output budget of the summary request. The prompt asks for terse
    /// bullets, and reasoning shares this budget.
    pub summary_max_tokens: u32,
    /// Output reserved in the window when the model's output limit is
    /// unknown.
    pub output_reserve_tokens: u32,
    /// Whether the clear stage runs before a summary.
    pub clear_enabled: bool,
    /// Tool output at the newest end that clearing leaves alone, in tokens.
    /// A model works from its latest results.
    pub clear_protect_tokens: u32,
    /// Least a clear must free. Clearing rewrites the request from the first
    /// cleared result on, so the provider's cache is rebuilt behind it: a
    /// clear that frees little is not worth that.
    pub clear_min_saved_tokens: u32,
    /// Results below this many tokens are left alone: the placeholder would
    /// save next to nothing.
    pub clear_min_result_tokens: u32,
}

impl Default for CompactionLimits {
    fn default() -> Self {
        Self::from_options(&rb_schema::config::CompactionOptions::default())
    }
}

impl CompactionLimits {
    pub fn from_options(options: &rb_schema::config::CompactionOptions) -> Self {
        Self {
            prune_output_chars: config::PRUNE_OUTPUT_CHARS.clamp_usize(options.prune_output_chars),
            tool_input_chars: config::TOOL_INPUT_CHARS.clamp_usize(options.tool_input_chars),
            latest_request_chars: config::LATEST_REQUEST_CHARS
                .clamp_usize(options.latest_request_chars),
            summary_max_tokens: config::SUMMARY_MAX_TOKENS.clamp_u32(options.summary_max_tokens),
            output_reserve_tokens: config::OUTPUT_RESERVE_TOKENS
                .clamp_u32(options.output_reserve_tokens),
            clear_enabled: options.clear.enabled,
            clear_protect_tokens: config::CLEAR_PROTECT_TOKENS
                .clamp_u32(options.clear.protect_tokens),
            clear_min_saved_tokens: config::CLEAR_MIN_SAVED_TOKENS
                .clamp_u32(options.clear.min_saved_tokens),
            clear_min_result_tokens: config::CLEAR_MIN_RESULT_TOKENS
                .clamp_u32(options.clear.min_result_tokens),
        }
    }
}

/// Most the `preserve` map of a boundary may hold, serialized. A plugin keeps
/// a pointer or a few facts here, not a document.
const MAX_PRESERVE_BYTES: usize = 64 * 1024;

/// Longest file list carried on a boundary.
const MAX_FILE_LIST: usize = 200;

/// How many summary requests one compaction may send: a retry with less
/// input after an overflow, a retry on the session's model when a configured
/// summary model fails, and a retry of a reply that stopped early. A reply
/// that never completes fails the compaction instead: a summary cut short
/// must not stand in for the messages it would summarize away.
const MAX_SUMMARY_ATTEMPTS: usize = 3;

/// Compaction settings for one session's model, resolved by the daemon from
/// the config and the model catalog.
#[derive(Clone, Debug, Default)]
pub struct CompactionSettings {
    /// Compact before a request near the window and after an overflow.
    pub auto: bool,
    /// Share of the usable window that triggers a compaction.
    pub threshold: f32,
    /// Estimated tokens of recent messages kept verbatim.
    pub keep_recent_tokens: u32,
    /// Model that writes the summary. `None` uses the session's model.
    pub summary_model: Option<String>,
    /// The session model's context window. `None` turns the threshold check
    /// off; overflow recovery still works.
    pub context_window: Option<u32>,
    /// The summary model's context window, when it differs.
    pub summary_context_window: Option<u32>,
    /// The summary model's output limit.
    pub summary_output_limit: OutputLimit,
    /// The tuning knobs of `rb.opt.compaction`.
    pub limits: CompactionLimits,
}

impl CompactionSettings {
    /// The part of the window a prompt may fill: the window minus the output
    /// reserved for the reply. `reserve` is the request's `max_tokens`. It
    /// counts at most a quarter of the window, so a model whose output limit
    /// rivals its window still gets room for a conversation.
    pub fn usable_window(&self, reserve: Option<u32>) -> Option<u32> {
        let window = self.context_window?;
        let reserve = reserve
            .unwrap_or(self.limits.output_reserve_tokens)
            .min(window / 4);
        Some(window.saturating_sub(reserve))
    }

    /// Whether the next request should be preceded by a compaction.
    pub fn should_compact(&self, session: &SessionRecord, reserve: Option<u32>) -> bool {
        if !self.auto {
            return false;
        }
        let Some(usable) = self.usable_window(reserve) else {
            return false;
        };
        f64::from(context_estimate(session)) > f64::from(self.threshold) * f64::from(usable)
    }
}

// ---- token estimates --------------------------------------------------------

/// Tokens for `chars` characters of text, at the usual four per token.
fn tokens_for_chars(chars: usize) -> u32 {
    u32::try_from(chars.div_ceil(4)).unwrap_or(u32::MAX)
}

/// Cost of the final request, after hooks and image preparation. A summary
/// has the user's role on the wire. Check it against the stored boundary
/// before attributing it separately from the user's own words.
pub fn request_breakdown(
    request: &ProviderRequest,
    transcript: &[TranscriptMessage],
) -> ContextBreakdown {
    let system = tokens_for_chars(request.system.iter().map(|b| b.text.len()).sum());
    // The JSON is what the provider sends, so it is what the tokens cost.
    let tools = tokens_for_chars(
        serde_json::to_string(&request.tools)
            .unwrap_or_default()
            .len(),
    );
    let mut parts = MessageTokens::default();
    let mut attachments = 0u32;
    let cleared = Cleared::new();
    for (index, message) in request.messages.iter().enumerate() {
        if message.role == Role::System {
            continue;
        }
        let mut chars = 0usize;
        parts.framing = parts.framing.saturating_add(4);
        for block in &message.content {
            parts.framing = parts.framing.saturating_add(2);
            let target = match block {
                ContentBlock::Image(image) => {
                    attachments = attachments.saturating_add(image_tokens(image));
                    continue;
                }
                ContentBlock::ToolUse { .. } => &mut parts.tool_calls,
                ContentBlock::ToolResult {
                    tool_name,
                    input,
                    cleared_at: None,
                    is_error: false,
                    ..
                } if tool_name.as_deref() == Some("use_skill") => {
                    if input
                        .as_ref()
                        .and_then(|v| v.get("skill"))
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.is_empty())
                    {
                        &mut parts.skills
                    } else {
                        &mut parts.skill_list
                    }
                }
                ContentBlock::ToolResult { .. } => &mut parts.tool_results,
                ContentBlock::Reminder { source, kind, .. }
                    if source == "core" && kind == "skills" =>
                {
                    &mut parts.skill_list
                }
                ContentBlock::SkillInvocation { .. } => &mut parts.skills,
                ContentBlock::ResourceMention { .. } | ContentBlock::FileMention { .. } => {
                    &mut parts.mentions
                }
                ContentBlock::Text { text }
                    if index == 0
                        && text.starts_with(SUMMARY_START)
                        && transcript
                            .iter()
                            .rev()
                            .find_map(boundary)
                            .is_some_and(|b| summary_message_text(b) == *text) =>
                {
                    &mut parts.summary
                }
                ContentBlock::Text { .. } | ContentBlock::Thinking { .. } => match message.role {
                    Role::User => &mut parts.user,
                    Role::Assistant => &mut parts.assistant,
                    Role::Tool => &mut parts.tool_results,
                    _ => &mut parts.notes,
                },
                _ => &mut parts.notes,
            };
            // Round once per message, as the estimator does. Tool images
            // move to attachments and never also count as result text.
            let bytes = if let ContentBlock::ToolResult {
                output,
                images,
                cleared_at: None,
                ..
            } = block
            {
                for image in images {
                    attachments = attachments.saturating_add(image_tokens(image));
                }
                output.len()
            } else {
                block_chars(block, &cleared)
            };
            let before = tokens_for_chars(chars);
            chars = chars.saturating_add(bytes);
            *target = target.saturating_add(tokens_for_chars(chars) - before);
        }
    }
    ContextBreakdown {
        system,
        tools,
        messages: parts.total(),
        attachments,
        parts: Some(parts),
    }
}

/// The calls whose outputs a compaction cleared, by id, with when.
type Cleared<'a> = HashMap<&'a str, u64>;

/// Every output an `OutputsCleared` marker in `messages` names.
fn cleared_outputs(messages: &[TranscriptMessage]) -> Cleared<'_> {
    messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::OutputsCleared {
                tool_use_ids,
                cleared_at,
                ..
            } => Some((tool_use_ids, *cleared_at)),
            _ => None,
        })
        .flat_map(|(ids, at)| ids.iter().map(move |id| (id.as_str(), at)))
        .collect()
}

/// Whether the message is an `OutputsCleared` marker.
fn is_clear_marker(message: &TranscriptMessage) -> bool {
    matches!(message.role, Role::System)
        && message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::OutputsCleared { .. }))
}

/// Characters an image counts for, at four per token, so the estimate that
/// decides when to compact sees what a picture costs.
fn image_chars(image: &ImageRef) -> usize {
    image_tokens(image) as usize * 4
}

/// Characters a block puts in front of the model.
fn block_chars(block: &ContentBlock, cleared: &Cleared<'_>) -> usize {
    match block {
        ContentBlock::Text { text } => text.len(),
        ContentBlock::Thinking { text, replay, .. } => {
            text.len() + replay.as_ref().map_or(0, replay_chars)
        }
        ContentBlock::ToolUse { name, input, .. } => name.len() + input.to_string().len(),
        ContentBlock::ToolResult {
            tool_use_id,
            output,
            cleared_at,
            images,
            ..
        } => {
            if cleared_at.is_some() || cleared.contains_key(tool_use_id.as_str()) {
                CLEARED_OUTPUT.len()
            } else {
                output.len() + images.iter().map(image_chars).sum::<usize>()
            }
        }
        ContentBlock::Image(image) => image_chars(image),
        ContentBlock::FileMention { path, content, .. } => path.len() + content.len(),
        ContentBlock::ResourceMention { uri, content, .. } => uri.len() + content.len(),
        ContentBlock::SkillInvocation { prompt, .. } => prompt.len(),
        ContentBlock::MonitorNotice {
            command,
            last_output,
            ..
        } => command.len() + last_output.as_ref().map_or(0, String::len),
        ContentBlock::JobNotice {
            command,
            last_output,
            ..
        } => command.len() + last_output.as_ref().map_or(0, String::len),
        ContentBlock::AgentNotice { agent, output, .. } => agent.len() + output.len(),
        // The tag and the attach line come on top of the text.
        ContentBlock::Reminder {
            source, kind, text, ..
        } => text.len() + source.len() + kind.len() + 64,
        // None of these reaches a provider.
        ContentBlock::Compaction { .. }
        | ContentBlock::OutputsCleared { .. }
        | ContentBlock::CommandNotice { .. }
        | ContentBlock::Unknown(_) => 0,
    }
}

/// Characters of opaque reasoning sent back with a thinking block.
fn replay_chars(replay: &ReasoningReplay) -> usize {
    match replay {
        ReasoningReplay::AnthropicRedacted { data } => data.len(),
        ReasoningReplay::OpenaiReasoning {
            summary,
            encrypted_content,
            ..
        } => {
            summary.iter().map(String::len).sum::<usize>()
                + encrypted_content.as_ref().map_or(0, String::len)
        }
    }
}

/// Estimated tokens a message adds to a request. Display-only messages add
/// none.
pub fn estimate_message(message: &TranscriptMessage) -> u32 {
    estimate_blocks(message, true, &Cleared::new())
}

/// Estimated tokens a message adds once it is kept behind a summary, where
/// its reasoning is no longer sent.
fn estimate_kept_message(message: &TranscriptMessage, cleared: &Cleared<'_>) -> u32 {
    estimate_blocks(message, false, cleared)
}

fn estimate_blocks(message: &TranscriptMessage, reasoning: bool, cleared: &Cleared<'_>) -> u32 {
    if matches!(message.role, Role::System) {
        return 0;
    }
    let blocks = message
        .content
        .iter()
        .filter(|block| reasoning || !matches!(block, ContentBlock::Thinking { .. }));
    // A few tokens of framing per message and per block.
    let (chars, count) = blocks.fold((0usize, 0u32), |(chars, count), block| {
        (chars + block_chars(block, cleared), count + 1)
    });
    tokens_for_chars(chars).saturating_add(4 + 2 * count)
}

fn estimate_messages(messages: &[TranscriptMessage], cleared: &Cleared<'_>) -> u32 {
    messages
        .iter()
        .map(|message| estimate_blocks(message, true, cleared))
        .fold(0, u32::saturating_add)
}

fn estimate_kept_messages(messages: &[TranscriptMessage], cleared: &Cleared<'_>) -> u32 {
    messages
        .iter()
        .map(|message| estimate_kept_message(message, cleared))
        .fold(0, u32::saturating_add)
}

/// The context the next request will occupy: the size the provider reported
/// for the last response (or the estimate a compaction or a clear left),
/// plus an estimate for the messages added since.
pub fn context_estimate(session: &SessionRecord) -> u32 {
    let since = session
        .messages
        .iter()
        .rposition(|m| {
            matches!(m.role, Role::Assistant) || boundary(m).is_some() || is_clear_marker(m)
        })
        .map_or(0, |index| index + 1);
    session
        .last_context_tokens
        .saturating_add(estimate_messages(
            &session.messages[since..],
            &Cleared::new(),
        ))
}

// ---- boundaries and the provider-facing history ----------------------------

/// The boundary a message carries, if it is a compaction marker.
fn boundary(message: &TranscriptMessage) -> Option<Boundary<'_>> {
    if !matches!(message.role, Role::System) {
        return None;
    }
    message.content.iter().find_map(|block| match block {
        ContentBlock::Compaction {
            summary,
            first_kept_id,
            files_read,
            files_modified,
            ..
        } => Some(Boundary {
            summary,
            first_kept_id: first_kept_id.as_deref(),
            files_read,
            files_modified,
        }),
        _ => None,
    })
}

#[derive(Clone, Copy)]
struct Boundary<'a> {
    summary: &'a str,
    first_kept_id: Option<&'a str>,
    files_read: &'a [String],
    files_modified: &'a [String],
}

/// The latest boundary and the index of the first message the provider sees
/// verbatim. Without a boundary that is the whole transcript.
fn active_window(messages: &[TranscriptMessage]) -> (usize, Option<Boundary<'_>>) {
    let Some((marker, found)) = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, m)| boundary(m).map(|b| (index, b)))
    else {
        return (0, None);
    };
    let start = found
        .first_kept_id
        .and_then(|id| messages[..marker].iter().position(|m| m.id == id))
        .unwrap_or(marker + 1);
    (start, Some(found))
}

/// Where the part of `messages` the model sees verbatim starts: the oldest
/// message the latest compaction kept, or the first message without one.
pub fn active_start(messages: &[TranscriptMessage]) -> usize {
    active_window(messages).0
}

/// The index of the latest compaction boundary.
pub fn latest_boundary(messages: &[TranscriptMessage]) -> Option<usize> {
    messages.iter().rposition(|m| boundary(m).is_some())
}

/// The messages the latest compaction summarized: from where the model's
/// view started before it to the oldest message it kept. `None` without a
/// compaction.
pub fn summarized_region(messages: &[TranscriptMessage]) -> Option<std::ops::Range<usize>> {
    let marker = latest_boundary(messages)?;
    let (end, _) = active_window(messages);
    let end = end.min(marker);
    let (start, _) = active_window(&messages[..marker]);
    Some(start.min(end)..end)
}

const SUMMARY_START: &str = "This session continues an earlier conversation that grew too long for the \
         context window. The summary below covers the earlier part. The messages after \
         it are verbatim. Continue the work from where it stands without asking the user \
         to repeat what the summary already says.\n\n<summary>\n";

/// The text the next model reads in place of the summarized messages.
fn summary_message_text(found: Boundary<'_>) -> String {
    let mut text = String::from(SUMMARY_START);
    text.push_str(found.summary.trim());
    text.push_str("\n</summary>");
    if !found.files_modified.is_empty() {
        text.push_str("\n\nFiles modified earlier: ");
        text.push_str(&found.files_modified.join(", "));
    }
    if !found.files_read.is_empty() {
        text.push_str("\n\nFiles read earlier: ");
        text.push_str(&found.files_read.join(", "));
    }
    text
}

/// A kept message as the provider sees it: without reasoning blocks.
///
/// Reasoning is signed against the prefix it was produced under, and a kept
/// message now follows a summary instead. Current Anthropic models reject
/// such blocks, and a replayed OpenAI reasoning item needs the items it was
/// paired with. The text and tool calls carry what matters. `None` when
/// nothing else is left.
fn without_reasoning(
    message: &TranscriptMessage,
    cleared: &Cleared<'_>,
) -> Option<ProviderMessage> {
    let content: Vec<ContentBlock> = message
        .content
        .iter()
        .filter(|block| !matches!(block, ContentBlock::Thinking { .. }))
        .map(|block| as_sent(block, cleared))
        .collect();
    (!content.is_empty()).then_some(ProviderMessage {
        role: message.role,
        content,
    })
}

/// A block as a request carries it: a tool result whose output was cleared
/// gets `cleared_at` and the drivers send the placeholder. The stored block
/// is not touched.
fn as_sent(block: &ContentBlock, cleared: &Cleared<'_>) -> ContentBlock {
    let mut block = block.clone();
    if let ContentBlock::ToolResult {
        tool_use_id,
        cleared_at,
        ..
    } = &mut block
        && let Some(at) = cleared.get(tool_use_id.as_str())
    {
        *cleared_at = Some(*at);
    }
    block
}

/// The history a provider request carries: from the latest compaction
/// boundary, the summary as one user message and then the kept messages;
/// without one, the whole transcript. Display-only messages are left out.
/// A tool result an `OutputsCleared` marker names goes out with `cleared_at`
/// set, which the drivers send as a placeholder.
///
/// Kept messages (the ones stored before the boundary) lose their reasoning
/// blocks, see [`without_reasoning`]. Messages stored after the boundary were
/// produced with the summary in front and replay unchanged. The result is a
/// function of the stored transcript alone, so a reload rebuilds it exactly.
pub fn provider_messages(messages: &[TranscriptMessage]) -> Vec<ProviderMessage> {
    let (start, found) = active_window(messages);
    let cleared = cleared_outputs(messages);
    // Where the kept messages end and the post-boundary ones begin.
    let marker = messages
        .iter()
        .rposition(|m| boundary(m).is_some())
        .unwrap_or(start);
    let summary = found.map(|found| ProviderMessage {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: summary_message_text(found),
        }],
    });
    summary
        .into_iter()
        .chain(
            messages
                .iter()
                .enumerate()
                .skip(start)
                .filter(|(_, m)| !matches!(m.role, Role::System))
                .filter_map(|(index, m)| {
                    if index < marker {
                        without_reasoning(m, &cleared)
                    } else {
                        Some(ProviderMessage {
                            role: m.role,
                            content: m.content.iter().map(|b| as_sent(b, &cleared)).collect(),
                        })
                    }
                }),
        )
        .collect()
}

// ---- cut point --------------------------------------------------------------

/// Whether the conversation ends inside a tool round: the model called tools
/// and its next request carries their results. The assistant message that
/// made the calls must go back with its reasoning intact, so a compaction
/// here cannot keep it. A note message delivered after the results is
/// stored before the request goes out, so it does not end the round.
fn in_tool_round(messages: &[TranscriptMessage]) -> bool {
    messages
        .iter()
        .rev()
        .find(|m| !matches!(m.role, Role::System | Role::Note))
        .is_some_and(|m| {
            m.content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
        })
}

/// The newest user message, rendered for the summary. A compaction inside a
/// tool round summarizes the request the model is still working on, and
/// carries its exact words so nothing of the ask is lost to paraphrase.
fn latest_user_request(
    messages: &[TranscriptMessage],
    limits: &CompactionLimits,
) -> Option<String> {
    let message = messages
        .iter()
        .rev()
        .find(|m| matches!(m.role, Role::User) && render_for_summary(m, limits).is_some())?;
    render_for_summary(message, limits).map(|text| clip(&text, limits.latest_request_chars))
}

/// The results of the tool round the conversation ends in, with the calls
/// that produced them, for the summary. A compaction inside a tool round
/// drops the assistant message that made the calls, so the model would
/// otherwise get back only the summarizer's account of what it just ran.
/// Outputs are carried verbatim up to `max_chars` in total. Past that they
/// are clipped, and once nothing is left they become a placeholder.
fn latest_round_results(
    messages: &[TranscriptMessage],
    max_chars: usize,
    limits: &CompactionLimits,
) -> Option<String> {
    let round = messages
        .iter()
        .rposition(|m| matches!(m.role, Role::Assistant))?;
    let calls: Vec<(&str, &str, &serde_json::Value)> = messages[round]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse {
                id, name, input, ..
            } => Some((id.as_str(), name.as_str(), input)),
            _ => None,
        })
        .collect();
    let mut left = max_chars;
    let mut parts: Vec<String> = Vec::new();
    for block in messages[round + 1..].iter().flat_map(|m| m.content.iter()) {
        let ContentBlock::ToolResult {
            tool_use_id,
            output,
            is_error,
            tool_name,
            ..
        } = block
        else {
            continue;
        };
        let call = calls.iter().find(|(id, ..)| *id == tool_use_id.as_str());
        let name = call
            .map(|(_, name, _)| *name)
            .or(tool_name.as_deref())
            .unwrap_or("tool");
        let kind = if *is_error { "error" } else { "result" };
        let length = output.chars().count();
        let body = if length <= left {
            left -= length;
            output.clone()
        } else if left > 0 {
            let clipped = clip(output, left);
            left = 0;
            clipped
        } else {
            pruned_placeholder(output)
        };
        let mut part = String::new();
        if let Some((_, _, input)) = call {
            part.push_str(&format!(
                "[assistant called {name}] {}\n",
                clip(&input.to_string(), limits.tool_input_chars)
            ));
        }
        part.push_str(&format!("[{name} {kind}]\n{body}"));
        parts.push(part);
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Where the user messages the model has not answered yet begin: the
/// trailing run of user messages, display-only ones and note messages aside.
/// A note delivered with the request is stored after the user's words, and
/// must not hide them. Tool results do not count, since a tool round is
/// handled on its own. `messages.len()` when the conversation ends on
/// anything else.
fn unanswered_start(messages: &[TranscriptMessage]) -> usize {
    let mut first = messages.len();
    for (index, message) in messages.iter().enumerate().rev() {
        match message.role {
            Role::System | Role::Note => {}
            Role::User
                if !message
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolResult { .. })) =>
            {
                first = index;
            }
            _ => break,
        }
    }
    first
}

/// The index of the first message to keep verbatim, or `None` when nothing
/// can be summarized.
///
/// A cut is valid when every tool call before it has its result before it,
/// so a call and its result always land on the same side, and when the
/// messages before it, new since the last boundary, hold at least one reply
/// from the model: a lone user message is no conversation to summarize. A
/// cut never lands past the start of the trailing user messages the model
/// has not answered yet: the next request answers them, so they go out
/// verbatim whatever their size, attachments included. Of the valid cuts,
/// the earliest whose kept part fits `budget` is chosen. When even the
/// latest valid cut keeps more than that, the latest one is used. A cut at
/// `messages.len()` keeps nothing.
pub fn choose_cut(messages: &[TranscriptMessage], start: usize, budget: u32) -> Option<usize> {
    let len = messages.len();
    let limit = unanswered_start(messages);
    let cleared = cleared_outputs(messages);
    let mut suffix = vec![0u32; len + 1];
    for index in (start..len).rev() {
        suffix[index] =
            suffix[index + 1].saturating_add(estimate_kept_message(&messages[index], &cleared));
    }

    let mut open: HashSet<&str> = HashSet::new();
    let mut seen_reply = false;
    let mut latest_valid = None;
    for (index, &kept) in suffix[..=limit].iter().enumerate().skip(start) {
        let at_message = messages.get(index);
        let candidate = seen_reply
            && open.is_empty()
            && at_message.is_none_or(|m| !matches!(m.role, Role::System));
        if candidate {
            if kept <= budget {
                return Some(index);
            }
            latest_valid = Some(index);
        }
        let Some(message) = at_message else {
            break;
        };
        if matches!(message.role, Role::Assistant) {
            seen_reply = true;
        }
        for block in &message.content {
            match block {
                ContentBlock::ToolUse { id, .. } => {
                    open.insert(id);
                }
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    open.remove(tool_use_id.as_str());
                }
                _ => {}
            }
        }
    }
    latest_valid
}

// ---- the summarizer's input -------------------------------------------------

/// One line in place of a large output.
fn pruned_placeholder(text: &str) -> String {
    format!(
        "[output pruned: {} lines, {} chars]",
        text.lines().count(),
        text.chars().count()
    )
}

/// `text`, or a placeholder when it is longer than `limit` bytes.
fn prune(text: &str, limit: usize) -> String {
    if text.len() > limit {
        pruned_placeholder(text)
    } else {
        text.to_string()
    }
}

/// `text` cut to `max` chars, marked when cut.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str(" […]");
    out
}

/// A message as plain text for the summarizer, with large outputs pruned and
/// reasoning left out. `None` for a message with nothing to say.
fn render_for_summary(message: &TranscriptMessage, limits: &CompactionLimits) -> Option<String> {
    let speaker = match message.role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
        Role::Note => "harness",
        Role::System => return None,
    };
    let mut parts: Vec<String> = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                parts.push(format!("[{speaker}]\n{}", text.trim()));
            }
            ContentBlock::Text { .. } | ContentBlock::Thinking { .. } => {}
            ContentBlock::ToolUse { name, input, .. } => {
                parts.push(format!(
                    "[assistant called {name}] {}",
                    clip(&input.to_string(), limits.tool_input_chars)
                ));
            }
            ContentBlock::ToolResult {
                output,
                is_error,
                tool_name,
                images,
                ..
            } => {
                let name = tool_name.as_deref().unwrap_or("tool");
                let kind = if *is_error { "error" } else { "result" };
                let mut text = format!(
                    "[{name} {kind}]\n{}",
                    prune(output, limits.prune_output_chars)
                );
                // Never the picture: its name, so the summary can keep it.
                for image in images {
                    text.push_str(&format!("\n[image: {}]", image.describe()));
                }
                parts.push(text);
            }
            ContentBlock::Image(image) => {
                parts.push(format!("[{speaker} attached image {}]", image.describe()));
            }
            ContentBlock::FileMention { path, content, .. } => {
                parts.push(format!(
                    "[user attached {path}]\n{}",
                    prune(content, limits.prune_output_chars)
                ));
            }
            ContentBlock::ResourceMention {
                server,
                uri,
                content,
                ..
            } => {
                parts.push(format!(
                    "[user attached {server}:{uri}]\n{}",
                    prune(content, limits.prune_output_chars)
                ));
            }
            ContentBlock::SkillInvocation { name, args, prompt } => {
                parts.push(format!(
                    "[user ran /{name} {args}]\n{}",
                    clip(prompt, limits.prune_output_chars)
                ));
            }
            ContentBlock::MonitorNotice { .. } => {
                if let Some(text) = model_text::monitor_notice(block) {
                    parts.push(format!(
                        "[monitor]\n{}",
                        clip(&text, limits.prune_output_chars)
                    ));
                }
            }
            ContentBlock::JobNotice { .. } => {
                if let Some(text) = model_text::job_notice(block) {
                    parts.push(format!(
                        "[background job]\n{}",
                        clip(&text, limits.prune_output_chars)
                    ));
                }
            }
            ContentBlock::AgentNotice { .. } => {
                if let Some(text) = model_text::agent_notice(block) {
                    parts.push(format!(
                        "[background agent]\n{}",
                        clip(&text, limits.prune_output_chars)
                    ));
                }
            }
            ContentBlock::Reminder {
                source, kind, text, ..
            } => {
                parts.push(format!(
                    "[note from {source}, {kind}]\n{}",
                    clip(text, limits.prune_output_chars)
                ));
            }
            ContentBlock::Compaction { .. }
            | ContentBlock::OutputsCleared { .. }
            | ContentBlock::CommandNotice { .. }
            | ContentBlock::Unknown(_) => {}
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

/// The name of each image in `messages`, oldest first.
fn region_images(messages: &[TranscriptMessage]) -> Vec<String> {
    let mut names = Vec::new();
    for block in messages.iter().flat_map(|m| m.content.iter()) {
        match block {
            ContentBlock::Image(image) => names.push(image.describe()),
            ContentBlock::ToolResult { images, .. } => {
                names.extend(images.iter().map(ImageRef::describe));
            }
            _ => {}
        }
    }
    names
}

/// Paths the file tools read and changed in `messages`.
fn touched_files(messages: &[TranscriptMessage]) -> (Vec<String>, Vec<String>) {
    let mut read = Vec::new();
    let mut modified = Vec::new();
    for block in messages.iter().flat_map(|m| m.content.iter()) {
        let ContentBlock::ToolUse { name, input, .. } = block else {
            continue;
        };
        let Some(path) = input.get("path").and_then(serde_json::Value::as_str) else {
            continue;
        };
        match name.as_str() {
            "read_file" => read.push(path.to_string()),
            "edit_file" | "write_file" => modified.push(path.to_string()),
            _ => {}
        }
    }
    (read, modified)
}

/// `earlier` then `later`, without repeats, keeping the most recent
/// [`MAX_FILE_LIST`].
fn merge_paths(earlier: &[String], later: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut merged: Vec<String> = Vec::new();
    // Walk newest first so a repeated path keeps its latest position.
    for path in later.into_iter().rev().chain(earlier.iter().rev().cloned()) {
        if seen.insert(path.clone()) {
            merged.push(path);
        }
    }
    merged.truncate(MAX_FILE_LIST);
    merged.reverse();
    merged
}

/// What the summarizer is given, before trimming to its window.
struct SummaryInput {
    previous_summary: Option<String>,
    /// The region's messages, rendered, oldest first.
    entries: Vec<String>,
    files_read: Vec<String>,
    files_modified: Vec<String>,
    /// The images of the region, by name. The pictures stay out of the
    /// summary request: the summary keeps what they were called.
    images: Vec<String>,
    instructions: Option<String>,
}

impl SummaryInput {
    /// The user message of the summary request, leaving out the oldest
    /// `omit` entries.
    fn render(&self, omit: usize) -> String {
        let mut out = String::new();
        if let Some(previous) = &self.previous_summary {
            out.push_str("<previous-summary>\n");
            out.push_str(previous.trim());
            out.push_str("\n</previous-summary>\n\n");
        }
        out.push_str("<conversation>\n");
        let omit = omit.min(self.entries.len());
        if omit > 0 {
            out.push_str(&format!(
                "[{omit} earlier messages left out to fit the summarizer's context]\n\n"
            ));
        }
        out.push_str(&self.entries[omit..].join("\n\n"));
        out.push_str("\n</conversation>\n");
        if !self.files_read.is_empty() {
            out.push_str("\n<files-read>\n");
            out.push_str(&self.files_read.join("\n"));
            out.push_str("\n</files-read>\n");
        }
        if !self.files_modified.is_empty() {
            out.push_str("\n<files-modified>\n");
            out.push_str(&self.files_modified.join("\n"));
            out.push_str("\n</files-modified>\n");
        }
        if !self.images.is_empty() {
            out.push_str("\n<images>\n");
            out.push_str(&self.images.join("\n"));
            out.push_str("\n</images>\n");
        }
        if let Some(instructions) = &self.instructions {
            out.push_str("\n<instructions>\n");
            out.push_str(instructions.trim());
            out.push_str("\n</instructions>\n");
        }
        out.push_str("\nWrite the summary now.");
        out
    }

    /// How many of the oldest entries must go for the input to fit
    /// `budget` tokens.
    fn omit_to_fit(&self, budget: Option<u32>) -> usize {
        let Some(budget) = budget else {
            return 0;
        };
        let mut total = tokens_for_chars(self.render(0).len());
        let mut omit = 0;
        while total > budget && omit + 1 < self.entries.len() {
            total = total.saturating_sub(tokens_for_chars(self.entries[omit].len() + 2));
            omit += 1;
        }
        omit
    }
}

// ---- running a compaction ---------------------------------------------------

/// What a compaction needs from its caller.
pub struct CompactionContext<'a> {
    pub provider: &'a dyn Provider,
    pub store: &'a dyn SessionLog,
    pub sink: &'a EventSink,
    pub cancel: Option<&'a CancellationToken>,
    /// The session's model, used when no summary model is configured and as
    /// the fallback when the configured one fails.
    pub session_model: &'a str,
    /// The provider the session's model belongs to, for the session's
    /// per-model totals.
    pub session_provider: &'a str,
    /// Where `COMPACT.md` is looked up.
    pub config_dir: Option<&'a Path>,
    /// Whether the project's `.rustbucket/COMPACT.md` counts: only in a workspace
    /// the user trusts.
    pub project_files: bool,
    pub cwd: &'a Path,
    /// The `max_tokens` of the session's requests, for the usable window.
    pub reserve: Option<u32>,
    /// The session's prompt, assembled again after a summary (plugins
    /// 16.4): a compaction breaks the cache anyway, so the prompt takes up
    /// what changed since the session started.
    pub prompt: Option<&'a crate::prompt::SessionPrompt>,
    /// Prices the summary request. A summary model that differs from the
    /// session's is priced at the session model's rates.
    pub pricing: &'a rb_schema::usage::ModelPricing,
}

/// How a compaction ended.
#[derive(Debug, PartialEq, Eq)]
pub enum CompactionOutcome {
    Compacted,
    /// Old tool outputs were cleared and that was enough: no summary was
    /// written and no boundary recorded.
    Cleared,
    /// Every message is recent enough to keep, or tool calls are still open.
    NothingToCompact,
    /// A `compact.before` hook asked for no compaction now, and said why.
    Skipped(String),
    Cancelled,
    /// The summary request failed. The session is unchanged and a
    /// `CompactionFailed` event went out.
    Failed(String),
}

/// Why one summary request did not produce a summary.
enum SummaryFailure {
    Cancelled,
    /// The reply arrived but is not a whole summary: cut short by the
    /// output limit, stopped for a reason other than the model's own, or
    /// abandoned by a stream that ended without a stop. Retried within
    /// [`MAX_SUMMARY_ATTEMPTS`], never written as a boundary.
    Incomplete(anyhow::Error),
    Error(anyhow::Error),
}

impl SummaryFailure {
    /// The error a failed compaction reports.
    fn into_error(self) -> anyhow::Error {
        match self {
            // `Cancelled` is answered before this is called.
            Self::Cancelled => anyhow::anyhow!("cancelled"),
            Self::Incomplete(err) | Self::Error(err) => err,
        }
    }
}

/// Summarize the older part of `session` and record the boundary.
///
/// Errors only when the session cannot be saved. Every other failure leaves
/// the session as it was and is reported in the outcome and as an event.
pub async fn compact(
    ctx: &CompactionContext<'_>,
    settings: &CompactionSettings,
    session: &mut SessionRecord,
    trigger: CompactionTrigger,
    instructions: Option<&str>,
) -> Result<CompactionOutcome> {
    let (start, previous) = active_window(&session.messages);
    let mut budget = settings.keep_recent_tokens;
    if let Some(usable) = settings.usable_window(ctx.reserve) {
        // The kept part must leave room for the conversation to go on.
        budget = budget.min(usable / 4);
    }
    let cleared = cleared_outputs(&session.messages);
    if trigger == CompactionTrigger::Manual {
        // A user who asks for a compaction expects one, even in a session
        // shorter than the budget: keep at most half of what is there.
        budget = budget.min(estimate_messages(&session.messages[start..], &cleared) / 2);
    }
    // Inside a tool round the open calls and their reasoning must stay
    // whole, and kept messages lose their reasoning. So the round is
    // summarized with everything before it and nothing is kept. The keep
    // budget then bounds the round's results carried verbatim instead.
    let round_results_chars = usize::try_from(budget)
        .unwrap_or(usize::MAX)
        .saturating_mul(4);
    let mid_round = in_tool_round(&session.messages);
    if mid_round {
        budget = 0;
    }
    let cut = choose_cut(&session.messages, start, budget)
        .filter(|&cut| !mid_round || cut == session.messages.len());

    let tokens_before = context_estimate(session);
    // Stage one, for a compaction the harness started on its own: old tool
    // outputs go before the conversation does. A user who typed `/compact`
    // asked for a summary, and a request the provider refused needs more
    // than a guess at what a clear frees.
    let mut clear = (trigger == CompactionTrigger::Auto && settings.limits.clear_enabled)
        .then(|| plan_clear(session, start, settings, ctx.reserve, tokens_before))
        .flatten();
    if cut.is_none() && clear.is_none() {
        return Ok(CompactionOutcome::NothingToCompact);
    }
    let hooks = ctx.sink.hooks();
    let reply = hooks
        .compact_before(&CompactCtx {
            session_id: session.id.clone(),
            trigger,
            context_tokens: tokens_before,
            context_window: settings.context_window,
            focus: instructions.map(str::to_string),
        })
        .await;
    let preserve = bounded_preserve(reply.preserve);
    let mut extra_instructions = None;
    let mut supplied_summary = None;
    match reply.directive {
        CompactDirective::Default => {}
        // A request the provider already refused has to shrink, so a skip
        // does not stop that one.
        CompactDirective::Skip { reason } if trigger != CompactionTrigger::Overflow => {
            tracing::info!(reason = %reason, "a hook skipped the compaction");
            return Ok(CompactionOutcome::Skipped(reason));
        }
        CompactDirective::Skip { reason } => {
            tracing::info!(reason = %reason, "ignored a hook's skip: the request is over the limit");
        }
        CompactDirective::Instructions(text) => extra_instructions = Some(text),
        // A hook that writes the summary owns the strategy: nothing is
        // cleared in its place.
        CompactDirective::Summary(text) => {
            supplied_summary = Some(text);
            clear = None;
        }
    }
    if let Some(plan) = clear {
        return clear_outputs(ctx, session, plan, tokens_before).await;
    }
    let Some(cut) = cut else {
        return Ok(CompactionOutcome::NothingToCompact);
    };
    let instructions = match (instructions.map(str::trim), extra_instructions.as_deref()) {
        (Some(focus), Some(extra)) if !focus.is_empty() => Some(format!("{focus}\n\n{extra}")),
        (_, Some(extra)) => Some(extra.to_string()),
        (focus, None) => focus.map(str::to_string),
    };
    let instructions = instructions.as_deref();

    ctx.sink.send(TurnEvent::CompactionStarted { trigger });
    let region = &session.messages[start..cut];

    let (read_now, modified_now) = touched_files(region);
    let files_modified = merge_paths(previous.map_or(&[][..], |p| p.files_modified), modified_now);
    let modified_set: HashSet<&String> = files_modified.iter().collect();
    let files_read: Vec<String> = merge_paths(previous.map_or(&[][..], |p| p.files_read), read_now)
        .into_iter()
        .filter(|path| !modified_set.contains(path))
        .collect();
    let input = SummaryInput {
        previous_summary: previous.map(|p| p.summary.to_string()),
        entries: region
            .iter()
            .filter_map(|m| render_for_summary(m, &settings.limits))
            .collect(),
        files_read: files_read.clone(),
        files_modified: files_modified.clone(),
        images: region_images(region),
        instructions: instructions
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
    };
    let summarized_messages = region
        .iter()
        .filter(|m| !matches!(m.role, Role::System))
        .count();
    let region_tokens = estimate_messages(region, &cleared);

    let system =
        crate::prompt::compaction_prompt(ctx.prompt, ctx.config_dir, ctx.cwd, ctx.project_files)
            .await;
    let written = match supplied_summary {
        // A hook wrote the summary: no summarizer call, no cost.
        Some(text) => Ok((text, Usage::default(), "hook".to_string())),
        None => summarize(ctx, settings, &system, &input).await,
    };
    let (summary, usage, model) = match written {
        Ok(reply) => reply,
        Err(SummaryFailure::Cancelled) => {
            ctx.sink.send(TurnEvent::CompactionFailed {
                trigger,
                error: "cancelled".to_string(),
            });
            return Ok(CompactionOutcome::Cancelled);
        }
        Err(failure) => {
            let error = format!("{:#}", failure.into_error());
            tracing::warn!(error = %error, trigger = trigger.label(), "compaction failed");
            ctx.sink.send(TurnEvent::CompactionFailed {
                trigger,
                error: error.clone(),
            });
            return Ok(CompactionOutcome::Failed(error));
        }
    };

    let mut summary = summary;
    if mid_round {
        if let Some(request) = latest_user_request(&session.messages, &settings.limits) {
            summary.push_str("\n\n## Latest user message, verbatim\n");
            summary.push_str(&request);
        }
        if let Some(results) =
            latest_round_results(&session.messages, round_results_chars, &settings.limits)
        {
            summary.push_str("\n\n## Results of the latest tool calls, verbatim\n");
            summary.push_str(&results);
        }
    }
    let first_kept_id = session.messages.get(cut).map(|m| m.id.clone());
    let marker = TranscriptMessage::new(
        Role::System,
        vec![ContentBlock::Compaction {
            summary,
            trigger,
            first_kept_id,
            tokens_before,
            tokens_after: 0,
            summarized_messages,
            files_read,
            files_modified,
            model,
            preserve: preserve.clone(),
        }],
    );
    // The context after: what was there, less the summarized messages and
    // the summary they replace, plus the new summary. Starting from the
    // provider's own figure keeps the system prompt and tools counted.
    let old_summary_tokens = previous.map_or(0, |p| {
        tokens_for_chars(summary_message_text(p).len()).saturating_add(4)
    });
    let new_summary_tokens = boundary(&marker).map_or(0, |b| {
        tokens_for_chars(summary_message_text(b).len()).saturating_add(4)
    });
    let kept_tokens = estimate_kept_messages(&session.messages[cut..], &cleared);
    let tokens_after = tokens_before
        .saturating_sub(region_tokens)
        .saturating_sub(old_summary_tokens)
        .saturating_add(new_summary_tokens)
        .max(new_summary_tokens.saturating_add(kept_tokens));
    let mut marker = marker;
    if let Some(ContentBlock::Compaction {
        tokens_after: after,
        ..
    }) = marker.content.first_mut()
    {
        *after = tokens_after;
    }

    session.messages.push(marker.clone());
    let summary_message_index = session.messages.len() - 1;
    session.last_context_tokens = tokens_after;
    // Priced, and listed, as the session's model: a different summary model
    // is billed at its rates.
    let spend = session.book_response(ctx.session_provider, ctx.session_model, ctx.pricing, &usage);
    // The summary's own request is not the conversation's: the breakdown of
    // the last real request no longer describes the context, and the next
    // one reports a fresh one.
    session.context_breakdown = None;
    session.touch();
    ctx.store.save(session).await?;
    tracing::info!(
        trigger = trigger.label(),
        tokens_before,
        tokens_after,
        summarized_messages,
        "compacted the conversation"
    );

    ctx.sink.send(TurnEvent::CompactionFinished {
        trigger,
        message: marker,
        last_context_tokens: tokens_after,
    });
    ctx.sink.send(TurnEvent::UsageUpdated {
        turn: usage.clone(),
        session_total: session.usage_total.clone(),
        last_context_tokens: tokens_after,
        session_cost: session.cost_usd,
        breakdown: None,
        spend: Some(spend),
    });
    notify_added(
        hooks,
        session,
        &session.messages[summary_message_index].clone(),
    )
    .await;
    notify_usage(hooks, session, usage, settings.context_window).await;
    hooks
        .compact_after(&CompactAfterCtx {
            session_id: session.id.clone(),
            trigger,
            summary_message_index,
            tokens_before,
            tokens_after,
            preserve,
        })
        .await;
    if let Some(prompt) = ctx.prompt {
        prompt.reassemble(rb_schema::prompt::EpochReason::Compaction);
    }
    Ok(CompactionOutcome::Compacted)
}

/// What stage one would clear.
struct ClearPlan {
    /// The calls whose outputs go, oldest first.
    tool_use_ids: Vec<String>,
    /// Estimated tokens it frees.
    tokens_saved: u32,
}

/// Tool results that bring instructions into the conversation: a loaded
/// skill, or an instruction file the model read. The model needs these for
/// the rest of the session, and a summary would blur them.
fn is_context_load(tool_name: Option<&str>, input: Option<&serde_json::Value>) -> bool {
    match tool_name {
        Some("use_skill") => true,
        Some("read_file") => input
            .and_then(|input| input.get("path"))
            .and_then(serde_json::Value::as_str)
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
            .is_some_and(|name| matches!(name, "AGENTS.md" | "CLAUDE.md" | "SKILL.md")),
        _ => false,
    }
}

/// What a tool result costs the context: its text and its pictures, the
/// same estimate `block_chars` makes. A clear drops both.
fn result_tokens(output: &str, images: &[ImageRef]) -> u32 {
    tokens_for_chars(output.len() + images.iter().map(image_chars).sum::<usize>())
}

/// Stage one: which old tool outputs to clear, or `None` when clearing would
/// not be enough and the conversation has to be summarized.
///
/// The newest outputs stay, up to a budget. Of the older ones, loaded skills
/// and instruction files stay and so does anything too small to matter. Only
/// results the model has answered are candidates: it has not read the ones
/// behind its latest reply yet. A clear is worth its cache rebuild only when
/// it frees `clear_min_saved_tokens` and brings the context back under the
/// threshold. Both limits shrink with a small window.
fn plan_clear(
    session: &SessionRecord,
    start: usize,
    settings: &CompactionSettings,
    reserve: Option<u32>,
    tokens_before: u32,
) -> Option<ClearPlan> {
    let usable = settings.usable_window(reserve)?;
    let limits = &settings.limits;
    let protect = limits.clear_protect_tokens.min(usable / 4);
    let min_saved = limits.clear_min_saved_tokens.min(usable / 8);
    let placeholder = tokens_for_chars(CLEARED_OUTPUT.len());
    let cleared = cleared_outputs(&session.messages);
    let answered = session
        .messages
        .iter()
        .rposition(|m| matches!(m.role, Role::Assistant))?;

    // The results the model has not read yet are the newest of all, so they
    // use up the protected budget first.
    let mut newer = session.messages[answered..]
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { output, images, .. } => Some(result_tokens(output, images)),
            _ => None,
        })
        .fold(0u32, u32::saturating_add);
    let mut saved = 0u32;
    let mut ids = Vec::new();
    for block in session.messages[start.min(answered)..answered]
        .iter()
        .rev()
        .flat_map(|m| m.content.iter().rev())
    {
        let ContentBlock::ToolResult {
            tool_use_id,
            output,
            tool_name,
            input,
            cleared_at,
            images,
            ..
        } = block
        else {
            continue;
        };
        if cleared_at.is_some() || cleared.contains_key(tool_use_id.as_str()) {
            continue;
        }
        let tokens = result_tokens(output, images);
        newer = newer.saturating_add(tokens);
        if newer <= protect
            || tokens < limits.clear_min_result_tokens
            || is_context_load(tool_name.as_deref(), input.as_ref())
        {
            continue;
        }
        saved = saved.saturating_add(tokens.saturating_sub(placeholder));
        ids.push(tool_use_id.clone());
    }
    if saved < min_saved {
        return None;
    }
    let after = f64::from(tokens_before.saturating_sub(saved));
    if after > f64::from(settings.threshold) * f64::from(usable) {
        return None;
    }
    ids.reverse();
    Some(ClearPlan {
        tool_use_ids: ids,
        tokens_saved: saved,
    })
}

/// Record a clear: one display-only marker behind the results it names. The
/// results themselves stay as the tools wrote them.
async fn clear_outputs(
    ctx: &CompactionContext<'_>,
    session: &mut SessionRecord,
    plan: ClearPlan,
    tokens_before: u32,
) -> Result<CompactionOutcome> {
    let tokens_after = tokens_before.saturating_sub(plan.tokens_saved);
    let count = plan.tool_use_ids.len();
    let marker = TranscriptMessage::new(
        Role::System,
        vec![ContentBlock::OutputsCleared {
            tool_use_ids: plan.tool_use_ids,
            cleared_at: now_unix(),
            tokens_before,
            tokens_after,
        }],
    );
    session.messages.push(marker.clone());
    session.last_context_tokens = tokens_after;
    session.context_breakdown = None;
    session.touch();
    ctx.store.save(session).await?;
    tracing::info!(
        count,
        tokens_before,
        tokens_after,
        "cleared old tool outputs"
    );
    ctx.sink.send(TurnEvent::MessageAdded {
        message: marker.clone(),
    });
    notify_added(ctx.sink.hooks(), session, &marker).await;
    Ok(CompactionOutcome::Cleared)
}

/// `preserve` as far as it fits [`MAX_PRESERVE_BYTES`]: keys in order, the
/// ones that do not fit left out.
fn bounded_preserve(
    preserve: BTreeMap<String, serde_json::Value>,
) -> BTreeMap<String, serde_json::Value> {
    let mut used = 0usize;
    let mut kept = BTreeMap::new();
    for (key, value) in preserve {
        let size = key.len() + value.to_string().len();
        if used + size > MAX_PRESERVE_BYTES {
            tracing::warn!(key = %key, size, "a hook's preserve entry is too large and was left out");
            continue;
        }
        used += size;
        kept.insert(key, value);
    }
    kept
}

/// Send the summary request, retrying with less input after an overflow, on
/// the session's model when a configured summary model fails, and once more
/// when a reply stopped early. Returns the summary, the usage, and the model
/// that wrote it.
async fn summarize(
    ctx: &CompactionContext<'_>,
    settings: &CompactionSettings,
    system: &str,
    input: &SummaryInput,
) -> std::result::Result<(String, Usage, String), SummaryFailure> {
    let mut models: Vec<&str> = Vec::new();
    if let Some(model) = settings.summary_model.as_deref() {
        models.push(model);
    }
    if !models.contains(&ctx.session_model) {
        models.push(ctx.session_model);
    }
    let max_tokens = settings
        .summary_output_limit
        .resolve(Some(settings.limits.summary_max_tokens));
    let window = settings.summary_context_window.or(settings.context_window);
    // Room for the prompt and the reply in the summarizer's window.
    let input_budget = window.map(|window| {
        window
            .saturating_sub(max_tokens.unwrap_or(settings.limits.summary_max_tokens))
            .saturating_sub(tokens_for_chars(system.len()))
            .saturating_mul(9)
            / 10
    });
    let mut omit = input.omit_to_fit(input_budget);
    let mut model_index = 0;
    let mut last_error = None;
    for _ in 0..MAX_SUMMARY_ATTEMPTS {
        let model = models[model_index];
        let request = ProviderRequest {
            model: model.to_string(),
            system: vec![SystemBlock {
                text: system.to_string(),
                cache: false,
            }],
            messages: vec![ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: input.render(omit),
                }],
            }],
            max_tokens,
            // A summary needs care, not deep reasoning, and the user waits
            // for it.
            reasoning_effort: ReasoningEffort::Low,
            ..Default::default()
        };
        match request_summary(ctx, request).await {
            Ok((text, usage)) => return Ok((text, usage, model.to_string())),
            Err(SummaryFailure::Cancelled) => return Err(SummaryFailure::Cancelled),
            Err(SummaryFailure::Incomplete(err)) => {
                // A cut-off reply would open a boundary over messages it
                // never covered. The request goes again, on the session's
                // model when a configured summary model stopped early.
                if model_index + 1 < models.len() {
                    tracing::warn!(
                        error = %err,
                        model,
                        "summary model stopped early; using the session model"
                    );
                    model_index += 1;
                } else {
                    tracing::warn!(error = %err, model, "summary stopped early; trying again");
                }
                last_error = Some(err);
            }
            Err(SummaryFailure::Error(err)) => {
                if is_context_overflow(&err) && omit + 1 < input.entries.len() {
                    // Drop the older half of what is left and try again.
                    omit += (input.entries.len() - omit) / 2;
                    tracing::warn!(omit, "summary request overflowed; retrying with less");
                } else if model_index + 1 < models.len() {
                    tracing::warn!(error = %err, model, "summary model failed; using the session model");
                    model_index += 1;
                } else {
                    return Err(SummaryFailure::Error(err));
                }
                last_error = Some(err);
            }
        }
    }
    Err(SummaryFailure::Error(last_error.unwrap_or_else(|| {
        anyhow::anyhow!("the summary request did not succeed")
    })))
}

/// One summary request: the reply's text and usage. Only a reply the model
/// finished on its own is a summary: one cut short by the output limit,
/// stopped for a reason other than the model's own, or abandoned by a stream
/// that ends without a stop is a failure even when text arrived — a partial
/// summary would still summarize away the messages behind the boundary it
/// opened.
async fn request_summary(
    ctx: &CompactionContext<'_>,
    request: ProviderRequest,
) -> std::result::Result<(String, Usage), SummaryFailure> {
    let exchange = async {
        let mut stream = ctx.provider.send(request).await?;
        let mut text = String::new();
        let mut usage = Usage::default();
        let mut stop_reason = None;
        while let Some(event) = stream.next().await {
            match event? {
                ProviderEvent::TextDelta { text: delta } => text.push_str(&delta),
                ProviderEvent::MessageStop {
                    stop_reason: reported,
                    usage: reported_usage,
                } => {
                    usage = reported_usage.unwrap_or_default();
                    stop_reason = Some(reported);
                    break;
                }
                _ => {}
            }
        }
        anyhow::Ok((text, usage, stop_reason))
    };
    let result = match ctx.cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => return Err(SummaryFailure::Cancelled),
            result = exchange => result,
        },
        None => exchange.await,
    };
    match result {
        Err(err) => Err(SummaryFailure::Error(err)),
        // The model finished its reply on its own and said something: that
        // text is the summary.
        Ok((text, usage, Some(StopReason::EndTurn))) => {
            if text.trim().is_empty() {
                Err(SummaryFailure::Error(anyhow::anyhow!(
                    "the summary request returned no text"
                )))
            } else {
                Ok((text.trim().to_string(), usage))
            }
        }
        // Any other end leaves a reply that is not the whole summary, be it
        // the output limit, a pause, or a refusal.
        Ok((_, _, Some(reason))) => Err(SummaryFailure::Incomplete(anyhow::anyhow!(
            "the summary reply stopped early ({})",
            stop_reason_label(&reason)
        ))),
        Ok((_, _, None)) => Err(SummaryFailure::Incomplete(anyhow::anyhow!(
            "the summary stream ended before the reply was complete"
        ))),
    }
}

#[cfg(test)]
#[path = "compact_tests.rs"]
mod tests;
