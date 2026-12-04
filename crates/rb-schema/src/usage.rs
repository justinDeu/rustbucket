//! Token usage, subscription windows and what a model costs.

use serde::{Deserialize, Serialize};

/// Token usage of one response, or a running total of several.
///
/// Every driver reports the same meaning for each field, whatever its API
/// calls them. APIs disagree on whether cached tokens are part of the input
/// count (OpenAI does, Anthropic reports only the uncached remainder), so
/// each driver converts to this one shape.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// All prompt tokens of the request, cached or not.
    #[serde(default)]
    pub input_tokens: u32,
    /// Tokens the model generated, reasoning included.
    #[serde(default)]
    pub output_tokens: u32,
    /// The part of `input_tokens` written to the provider's prompt cache.
    /// APIs that cache implicitly and report no write count get an estimate
    /// (see [`cache_creation_or_uncached_remainder`]).
    #[serde(default)]
    pub cache_creation_tokens: Option<u32>,
    /// `cache_creation_tokens` is that estimate, not a count the provider
    /// reported. Such tokens are plain input and bill at the input price.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_creation_estimated: bool,
    /// The part of `input_tokens` served from the provider's prompt cache.
    #[serde(default)]
    pub cache_read_tokens: Option<u32>,
    /// The part of `output_tokens` spent on reasoning, when reported.
    #[serde(default)]
    pub reasoning_tokens: Option<u32>,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_creation_tokens =
            sum_opt(self.cache_creation_tokens, other.cache_creation_tokens);
        self.cache_creation_estimated |= other.cache_creation_estimated;
        self.cache_read_tokens = sum_opt(self.cache_read_tokens, other.cache_read_tokens);
        self.reasoning_tokens = sum_opt(self.reasoning_tokens, other.reasoning_tokens);
    }

    pub fn total_tokens(&self) -> u32 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Tokens the conversation occupies in the model's context window once
    /// this response has been received: the whole prompt plus the reply,
    /// which is part of the next prompt. Meaningful for a single response,
    /// not for a running total.
    ///
    /// Reasoning tokens are counted. A provider that does not carry
    /// reasoning into the next request makes this a slight overestimate
    /// until the next response reports its real prompt size.
    pub fn context_tokens(&self) -> u32 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

fn sum_opt(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (None, None) => None,
        (Some(x), None) | (None, Some(x)) => Some(x),
        (Some(x), Some(y)) => Some(x.saturating_add(y)),
    }
}

/// What one model used in a session and what it cost. A session that
/// switches models keeps one entry per provider and model, in the order they
/// first answered.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub provider: String,
    pub model: String,
    /// The sum of this model's responses, compaction summaries included.
    #[serde(default)]
    pub usage: Usage,
    /// Dollars at this model's price. `None` once one of its responses could
    /// not be priced, because a partial sum would read as a real one.
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

/// One response the session paid for, as a cost view lists it: when it
/// answered, what answered, what it used and what that cost. Every model
/// response of the session has a row, a compaction summary and a plugin's
/// own model call included.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResponseSpend {
    /// Unix milliseconds.
    pub at_ms: u64,
    pub provider: String,
    pub model: String,
    pub usage: Usage,
    /// Dollars at the model's price. `None` when the price is not known, so
    /// the row says unknown instead of free.
    #[serde(default)]
    pub cost_usd: Option<f64>,
}

/// The most spend rows a cost view lists. The ledger keeps them all; a
/// report or a view holds the newest ones, because the totals are the
/// session's own sums and not the rows'.
pub const MAX_SPEND_ROWS: usize = 500;

/// One ChatGPT/Codex subscription rate-limit window.
///
/// Mirrors a single entry from the `wham/usage` `rate_limit` payload — either
/// the 5-hour rolling window or the weekly cap. Account-wide (not per turn),
/// so it is reported separately from per-turn [`Usage`]. All fields are
/// optional because the endpoint's shape is unstable across versions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionWindow {
    /// Fraction of the window remaining, 0–100. `None` when the server did
    /// not report a percentage.
    #[serde(default)]
    pub percent_left: Option<f32>,
    /// Epoch-millis timestamp (UTC) at which the window resets. Normalized to
    /// milliseconds regardless of whether the server sent ms or seconds.
    /// `None` when not reported.
    #[serde(default)]
    pub reset_at_ms: Option<u64>,
    /// Window length in seconds, when reported (5h ≈ 18_000, week ≈ 604_800).
    /// Useful for display and for disambiguating the two windows.
    #[serde(default)]
    pub limit_window_seconds: Option<u64>,
}

/// Parsed ChatGPT/Codex subscription usage: the 5-hour rolling window and the
/// weekly cap. Either may be absent when the server omits it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionUsage {
    #[serde(default)]
    pub five_hour: Option<SubscriptionWindow>,
    #[serde(default)]
    pub weekly: Option<SubscriptionWindow>,
}

/// Account-wide subscription limits for a registered provider. An unsupported
/// endpoint, an absent report and a failed fetch are different from zero left.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum ProviderUsage {
    Available(SubscriptionUsage),
    Absent,
    Unsupported,
    Error(String),
}

/// What a model costs to use, as the daemon's registry knows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ModelPricing {
    /// Billed per token. Prices are US dollars per million tokens.
    PerToken {
        input: f64,
        output: f64,
        /// Cached prompt tokens read. `None` bills them as plain input.
        cache_read: Option<f64>,
        /// Prompt tokens written to the cache. `None` bills them as plain
        /// input.
        cache_write: Option<f64>,
    },
    /// A flat plan covers the use, so a session has no dollar cost: a
    /// ChatGPT sign-in, or a registry price of zero.
    Subscription,
    /// The registry has no price for this model.
    #[default]
    Unknown,
}

impl ModelPricing {
    /// Dollars one response cost. A flat plan costs nothing, and `None` means
    /// the price is not known.
    ///
    /// `usage.input_tokens` counts every prompt token, so the cached parts
    /// come out of it. A cache-write count the provider only estimated is
    /// plain input: such providers charge nothing extra for the write, and
    /// pricing it at the cache-write rate would misstate the bill both ways.
    pub fn cost(&self, usage: &Usage) -> Option<f64> {
        let (input, output, cache_read, cache_write) = match self {
            Self::PerToken {
                input,
                output,
                cache_read,
                cache_write,
            } => (*input, *output, *cache_read, *cache_write),
            Self::Subscription => return Some(0.0),
            Self::Unknown => return None,
        };
        let read = u64::from(usage.cache_read_tokens.unwrap_or(0));
        let written = match usage.cache_creation_estimated {
            true => 0,
            false => u64::from(usage.cache_creation_tokens.unwrap_or(0)),
        };
        let plain = u64::from(usage.input_tokens).saturating_sub(read + written);
        let dollars = plain as f64 * input
            + read as f64 * cache_read.unwrap_or(input)
            + written as f64 * cache_write.unwrap_or(input)
            + f64::from(usage.output_tokens) * output;
        Some(dollars / 1_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_bills_reported_cache_writes_at_the_write_price() {
        let price = ModelPricing::PerToken {
            input: 3.0,
            output: 15.0,
            cache_read: Some(0.3),
            cache_write: Some(3.75),
        };
        let usage = Usage {
            input_tokens: 10_000,
            output_tokens: 100,
            cache_creation_tokens: Some(4_000),
            cache_creation_estimated: false,
            cache_read_tokens: Some(5_000),
            reasoning_tokens: None,
        };
        let expected = (1_000.0 * 3.0 + 5_000.0 * 0.3 + 4_000.0 * 3.75 + 100.0 * 15.0) / 1e6;
        assert!((price.cost(&usage).unwrap() - expected).abs() < 1e-12);
    }

    #[test]
    fn cost_of_a_plan_is_zero_and_of_an_unknown_price_is_none() {
        let usage = Usage {
            input_tokens: 5,
            ..Default::default()
        };
        assert_eq!(ModelPricing::Subscription.cost(&usage), Some(0.0));
        assert_eq!(ModelPricing::Unknown.cost(&usage), None);
    }
}
