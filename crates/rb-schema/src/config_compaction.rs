//! The compaction tuning knobs of `rb.opt.compaction`: their defaults and
//! bounds. The defaults are the numbers compaction ran with before they were
//! options.

use crate::knob::Knob;
use serde::{Deserialize, Serialize};

/// Tool output longer than this (chars) is replaced by a placeholder in the
/// text the summarizer reads.
pub const PRUNE_OUTPUT_CHARS: Knob = Knob::new(4_000, 200, 200_000);
/// Tool call arguments longer than this (chars) are cut in the summarizer's
/// input.
pub const TOOL_INPUT_CHARS: Knob = Knob::new(1_500, 100, 100_000);
/// Longest stretch (chars) of the newest user message carried verbatim when a
/// compaction runs inside a tool round.
pub const LATEST_REQUEST_CHARS: Knob = Knob::new(8_000, 500, 200_000);
/// Output budget of the summary request, in tokens.
pub const SUMMARY_MAX_TOKENS: Knob = Knob::new(16_000, 1_000, 128_000);
/// Output reserved in the window when the model's output limit is unknown.
pub const OUTPUT_RESERVE_TOKENS: Knob = Knob::new(20_000, 1_000, 128_000);
/// Tool output at the newest end that clearing leaves alone, in tokens.
pub const CLEAR_PROTECT_TOKENS: Knob = Knob::new(40_000, 1_000, 1_000_000);
/// Least a clear must free, in tokens.
pub const CLEAR_MIN_SAVED_TOKENS: Knob = Knob::new(20_000, 1_000, 1_000_000);
/// Results below this many tokens are not cleared.
pub const CLEAR_MIN_RESULT_TOKENS: Knob = Knob::new(200, 1, 100_000);

/// `rb.opt.compaction.clear`: the stage that replaces old tool output with a
/// placeholder before a conversation is summarized.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClearOptions {
    pub enabled: bool,
    pub protect_tokens: u32,
    pub min_saved_tokens: u32,
    pub min_result_tokens: u32,
}

impl Default for ClearOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            protect_tokens: CLEAR_PROTECT_TOKENS.default_u32(),
            min_saved_tokens: CLEAR_MIN_SAVED_TOKENS.default_u32(),
            min_result_tokens: CLEAR_MIN_RESULT_TOKENS.default_u32(),
        }
    }
}

impl ClearOptions {
    pub fn check(&self) -> Result<(), String> {
        CLEAR_PROTECT_TOKENS.check(
            "compaction.clear.protect_tokens",
            self.protect_tokens.into(),
        )?;
        CLEAR_MIN_SAVED_TOKENS.check(
            "compaction.clear.min_saved_tokens",
            self.min_saved_tokens.into(),
        )?;
        CLEAR_MIN_RESULT_TOKENS.check(
            "compaction.clear.min_result_tokens",
            self.min_result_tokens.into(),
        )
    }
}
