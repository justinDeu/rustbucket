//! The status snapshot: what a client shows about a session at a glance,
//! worked out by the daemon so every client agrees on it.

use crate::model::ReasoningEffort;
use crate::usage::{SubscriptionUsage, Usage};
use serde::{Deserialize, Serialize};

/// How full the model's context window is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextStatus {
    /// Tokens the conversation holds after the last response: its whole
    /// prompt, cached or not, plus the reply that joins the next prompt.
    #[serde(default)]
    pub used: u64,
    /// The model's window. `None` when the catalog does not know it.
    #[serde(default)]
    pub window: Option<u32>,
    /// `used` over `window`, rounded to the nearest percent and held at 100.
    /// `None` without a window.
    #[serde(default)]
    pub percent: Option<u32>,
}

impl ContextStatus {
    pub fn of(used: u64, window: Option<u32>) -> Self {
        let percent = window.filter(|w| *w > 0).map(|window| {
            let window = u64::from(window);
            // Rounded half up in integers: no float rounding at .5.
            ((used.saturating_mul(100) + window / 2) / window).min(100) as u32
        });
        Self {
            used,
            window,
            percent,
        }
    }
}

/// Where the tokens of a request go, by what they carry. An estimate made
/// where the request is assembled, at the same four characters a token the
/// context figure estimates with, so the shares are a guide and not a bill.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBreakdown {
    /// The assembled system prompt: the base sections, the instruction
    /// files, the environment.
    #[serde(default)]
    pub system: u32,
    /// The schemas of the tools the request offers.
    #[serde(default)]
    pub tools: u32,
    /// The transcript messages the request sends, tool calls and results
    /// included.
    #[serde(default)]
    pub messages: u32,
    /// The pictures the request carries.
    #[serde(default)]
    pub attachments: u32,
}

impl ContextBreakdown {
    /// Every category together.
    pub fn total(&self) -> u32 {
        self.system
            .saturating_add(self.tools)
            .saturating_add(self.messages)
            .saturating_add(self.attachments)
    }
}

/// The tokens of the last response by what they were billed as. The parts do
/// not overlap: `input` is the prompt that was neither read from the cache
/// nor written to it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSplit {
    #[serde(default)]
    pub input: u32,
    #[serde(default)]
    pub cache_read: u32,
    #[serde(default)]
    pub cache_write: u32,
    #[serde(default)]
    pub output: u32,
}

impl UsageSplit {
    pub fn of(usage: &Usage) -> Self {
        let cache_read = usage.cache_read_tokens.unwrap_or(0);
        // A write count the provider only estimated is plain input.
        let cache_write = match usage.cache_creation_estimated {
            true => 0,
            false => usage.cache_creation_tokens.unwrap_or(0),
        };
        Self {
            input: usage
                .input_tokens
                .saturating_sub(cache_read)
                .saturating_sub(cache_write),
            cache_read,
            cache_write,
            output: usage.output_tokens,
        }
    }
}

/// A session's state as a status line shows it. Each snapshot is complete: a
/// client replaces what it holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    /// The reasoning effort the session's next turn runs with.
    #[serde(default)]
    pub effort: Option<ReasoningEffort>,
    /// The permission mode.
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub context: ContextStatus,
    /// The last response's tokens. `None` until the session has had one in
    /// this daemon's run.
    #[serde(default)]
    pub last_usage: Option<UsageSplit>,
    /// Where the context's tokens go, as the last request was assembled.
    /// `None` until a request has been made, and after a compaction or a
    /// rewind changed the conversation's shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<ContextBreakdown>,
    /// What the session has cost in US dollars. `None` when a response could
    /// not be priced, and `0` while nothing is billed, as on a flat plan.
    #[serde(default)]
    pub session_cost: Option<f64>,
    /// The provider's account windows. `None` for a provider that has none.
    #[serde(default)]
    pub rate_limits: Option<SubscriptionUsage>,
    /// Messages typed during a turn that wait for it to end.
    #[serde(default)]
    pub queued_inputs: u32,
    /// Background shell jobs that are running.
    #[serde(default)]
    pub running_jobs: u32,
    /// Child agents that are running.
    #[serde(default)]
    pub running_agents: u32,
    /// The session has self-dev rights: its agent may move the daemon onto
    /// a binary it built.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub self_dev: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_rounds_to_the_nearest_and_holds_at_100() {
        assert_eq!(ContextStatus::of(84_000, Some(200_000)).percent, Some(42));
        assert_eq!(ContextStatus::of(1_004, Some(1_000)).percent, Some(100));
        assert_eq!(ContextStatus::of(5_000, Some(1_000)).percent, Some(100));
        assert_eq!(ContextStatus::of(5, Some(1_000)).percent, Some(1));
        assert_eq!(ContextStatus::of(4, Some(1_000)).percent, Some(0));
        assert_eq!(ContextStatus::of(0, Some(1_000)).percent, Some(0));
    }

    #[test]
    fn no_window_means_no_percent() {
        assert_eq!(ContextStatus::of(5_000, None).percent, None);
        assert_eq!(ContextStatus::of(5_000, Some(0)).percent, None);
    }

    #[test]
    fn the_split_takes_the_cached_parts_out_of_the_input() {
        let usage = Usage {
            input_tokens: 10_000,
            output_tokens: 100,
            cache_creation_tokens: Some(4_000),
            cache_read_tokens: Some(5_000),
            ..Usage::default()
        };
        assert_eq!(
            UsageSplit::of(&usage),
            UsageSplit {
                input: 1_000,
                cache_read: 5_000,
                cache_write: 4_000,
                output: 100
            }
        );
    }

    #[test]
    fn an_estimated_cache_write_is_plain_input() {
        let usage = Usage {
            input_tokens: 900,
            cache_creation_tokens: Some(300),
            cache_creation_estimated: true,
            cache_read_tokens: Some(100),
            ..Usage::default()
        };
        let split = UsageSplit::of(&usage);
        assert_eq!((split.input, split.cache_write), (800, 0));
    }
}
