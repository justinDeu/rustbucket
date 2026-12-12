//! What a running turn reports: the events the loop, the tool executor and
//! compaction send while a turn runs (`TurnEvent`), and why a turn failed
//! (`FailureKind`).
//!
//! Each variant has the name and fields of the `ServerEvent` variant it
//! becomes, and `From<TurnEvent> for ServerEvent` (in `rb-ipc`) maps one onto
//! the other, so a host that forwards turn events to clients keeps the wire
//! as it is. Events only a host sends (`TurnCancelled`, `TurnReady`, the
//! replies to requests) are not turn events, and neither is
//! `BatchApprovalRequested`: a turn that pauses for approval returns its
//! asks, and the host announces them. The stream protocol 2 carries to
//! clients is `rb_ipc::stream`.

use crate::hook::PatchChange;
use crate::status::ContextBreakdown;
use crate::transcript::{CompactionTrigger, NoteLifetime, TranscriptMessage};
use crate::usage::{ResponseSpend, SubscriptionUsage, Usage};
use serde::{Deserialize, Serialize};

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum TurnEvent {
    MessageAdded {
        message: TranscriptMessage,
    },

    AssistantMessageStart,
    AssistantTextDelta {
        text: String,
    },
    AssistantThinkingDelta {
        text: String,
    },
    AssistantToolUseStart {
        id: String,
        name: String,
    },
    AssistantToolUseDelta {
        id: String,
        partial_json: String,
    },
    AssistantToolUseStop {
        id: String,
    },
    AssistantMessageFinished {
        message: TranscriptMessage,
    },

    UsageUpdated {
        turn: Usage,
        session_total: Usage,
        last_context_tokens: u32,
        /// What the session has cost in US dollars. `None` when a response
        /// could not be priced.
        #[serde(default)]
        session_cost: Option<f64>,
        /// Where the tokens of the request this response answers went, as it
        /// was assembled. `None` for a response whose request is not the
        /// conversation's own (a compaction summary).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        breakdown: Option<ContextBreakdown>,
        /// The ledger row the response added, for a client that lists the
        /// session's spend. `None` when the response was not booked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spend: Option<ResponseSpend>,
    },
    /// Account-level subscription usage for the active provider, when it
    /// exposes one. Carries the last-known snapshot.
    SubscriptionUsageUpdated {
        usage: SubscriptionUsage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// Compaction began summarizing the conversation.
    CompactionStarted {
        trigger: CompactionTrigger,
    },
    /// The conversation was compacted. `message` is the display-only boundary
    /// message (a `Compaction` block) appended to the transcript;
    /// `last_context_tokens` is the context estimate after it.
    CompactionFinished {
        trigger: CompactionTrigger,
        message: TranscriptMessage,
        last_context_tokens: u32,
    },
    /// Compaction failed or was cancelled. Nothing changed in the session.
    CompactionFailed {
        trigger: CompactionTrigger,
        error: String,
    },

    ToolExecuted {
        tool: String,
        args: serde_json::Value,
        result: String,
    },
    ToolError {
        tool: String,
        args: serde_json::Value,
        error: String,
    },
    /// A tool call was refused by the permission policy, before it ran.
    /// `ToolError` follows with the result the model sees.
    ToolDenied {
        tool: String,
        args: serde_json::Value,
        reason: String,
    },
    /// The auto reviewer starts judging a call the gate did not settle.
    /// Display only: the call's verdict follows as a result, a card or a
    /// denial. One event per reviewed call, sent before the reviews of the
    /// batch run.
    ToolReviewStarted {
        tool_use_id: String,
    },
    /// The auto reviewer's provider circuit opened (`open = true`) or closed
    /// again. While it is open no call is reviewed: every one that would
    /// have been is the user's card. The circuit is the session's: a run
    /// that keeps a call back while it is open says so again.
    AutoReviewCircuit {
        open: bool,
    },
    /// Something the auto reviewer did that the owner reads in the
    /// transcript: a review whose every attempt failed, the circuit pausing
    /// reviews, the circuit resuming them.
    AutoReviewNotice {
        notice: AutoReviewNotice,
    },
    /// A slice of the live output of a running tool call. Display only: the
    /// model never sees it and the final `tool_result` replaces it. Anything
    /// dropped while coalescing is counted in `skipped_bytes`.
    ToolOutputDelta {
        tool_use_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "is_zero")]
        skipped_bytes: u64,
    },

    /// The turn stopped because it reached its `max_turns`.
    TurnLimitReached {
        session_id: String,
        max_turns: u32,
    },
    /// One note of the note message just added.
    MessageInjected {
        message_index: usize,
        key: String,
        source: String,
        /// The note's `kind`, under another name: `kind` is the tag of the
        /// protocol 2 message that carries an event.
        note_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attach: Option<String>,
        lifetime: NoteLifetime,
        bytes: usize,
    },
    /// A hook changed a tool call or its result.
    HookPatched {
        tool_use_id: String,
        event: String,
        owner: String,
        change: PatchChange,
    },
    /// A request failed for a transient reason before any content arrived,
    /// and the provider layer sends it again at `retry_at`. Display only:
    /// nothing is recorded. The next event of the request (its start, its
    /// content, another retry or the error that ends the turn) supersedes it.
    ProviderRetry {
        /// Which retry this is, counting from 1.
        attempt: u32,
        max_retries: u32,
        cause: RetryCause,
        /// The HTTP status of the failed attempt, when it had one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        /// The failure, in words for the user.
        reason: String,
        /// The wait before the next attempt, in milliseconds.
        delay_ms: u64,
        /// When the next attempt goes out, in milliseconds since the Unix
        /// epoch, so a client counts down without further events.
        retry_at: u64,
    },
}

/// What the auto reviewer tells the owner in the transcript, as data a
/// client words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutoReviewNotice {
    /// Every attempt of one review failed: the call asks the owner.
    Failed {
        provider: String,
        model: String,
        /// The typed cause of each attempt, in order (`timeout`, `HTTP 429`).
        attempts: Vec<String>,
    },
    /// Failed reviews in a row opened the circuit: calls go to the owner
    /// unreviewed until the next call after `retry_in_secs` tries again.
    Paused { failures: u32, retry_in_secs: u64 },
    /// A review answered again and closed the circuit.
    Resumed,
}

impl AutoReviewNotice {
    /// The notice as the transcript reads it.
    pub fn text(&self) -> String {
        match self {
            Self::Failed {
                provider,
                model,
                attempts,
            } => {
                let times = match attempts.len() {
                    1 => "once".to_string(),
                    n => format!("{n} times"),
                };
                format!(
                    "Auto review with {provider}/{model} failed {times} ({}). Asking you instead.",
                    attempts.join(", ")
                )
            }
            Self::Paused {
                failures,
                retry_in_secs,
            } => format!(
                "Auto review paused after {failures} failed reviews in a row. Calls ask you until the next one after {retry_in_secs}\u{a0}s tries the reviewer again."
            ),
            Self::Resumed => "Auto review resumed: the reviewer answered again.".to_string(),
        }
    }
}

/// Why a request is sent again: the transient kinds of provider failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryCause {
    /// The provider throttled the request (HTTP 429).
    RateLimited,
    /// The provider is shedding load (HTTP 529).
    Overloaded,
    /// The provider failed on its side (5xx).
    Server,
    /// The connection failed or the stream broke off.
    Connection,
}

/// Why a turn did not succeed, as a tag a program can branch on. The same
/// tags are the `code` of an `error` event of `rb_ipc::stream`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// The provider failed: a server error, a refused request, a dropped
    /// connection.
    ProviderError,
    /// The provider rejected the credential, or there was none.
    AuthError,
    /// The provider throttled the request, or the plan's allowance is spent.
    RateLimited,
    /// The conversation does not fit the model's context window.
    ContextOverflow,
    /// The turn reached its `max_turns`.
    MaxTurns,
    /// The run reached its time limit.
    Timeout,
    /// A tool call needed an answer nobody could give.
    NeedsInput,
    /// The run was set up wrongly: an unknown provider, mode or agent.
    ConfigError,
    /// A final answer did not match the output schema requested by the client.
    InvalidOutput,
    /// The daemon failed.
    Internal,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProviderError => "provider_error",
            Self::AuthError => "auth_error",
            Self::RateLimited => "rate_limited",
            Self::ContextOverflow => "context_overflow",
            Self::MaxTurns => "max_turns",
            Self::Timeout => "timeout",
            Self::NeedsInput => "needs_input",
            Self::ConfigError => "config_error",
            Self::InvalidOutput => "invalid_output",
            Self::Internal => "internal",
        }
    }

    /// The kind a tag names. A tag this build does not know is `Internal`.
    pub fn from_code(code: &str) -> Self {
        [
            Self::ProviderError,
            Self::AuthError,
            Self::RateLimited,
            Self::ContextOverflow,
            Self::MaxTurns,
            Self::Timeout,
            Self::NeedsInput,
            Self::ConfigError,
            Self::InvalidOutput,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == code)
        .unwrap_or(Self::Internal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failure_kinds_round_trip_through_their_tags() {
        for kind in [
            FailureKind::ProviderError,
            FailureKind::AuthError,
            FailureKind::RateLimited,
            FailureKind::ContextOverflow,
            FailureKind::MaxTurns,
            FailureKind::Timeout,
            FailureKind::NeedsInput,
            FailureKind::ConfigError,
            FailureKind::InvalidOutput,
            FailureKind::Internal,
        ] {
            assert_eq!(FailureKind::from_code(kind.as_str()), kind);
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                json!(kind.as_str()),
                "the serde tag is the code"
            );
        }
        assert_eq!(FailureKind::from_code("error"), FailureKind::Internal);
    }
}
