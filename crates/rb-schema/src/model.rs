//! Model settings shared by requests, sessions and agent definitions.

use serde::{Deserialize, Serialize};

/// How much reasoning to ask the model for.
///
/// `Off` asks for no reasoning where the model allows that and the least
/// reasoning it accepts where it does not. `Xhigh` and `Max` exist because
/// Anthropic and OpenAI document them. A model that lacks a level gets the
/// nearest one it has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Off,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

impl ReasoningEffort {
    /// Every level, lowest first.
    pub const ALL: [ReasoningEffort; 6] = [
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    /// The name used in config files, the IPC protocol, and the UI.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Parse a level name, ignoring case.
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim();
        Self::ALL
            .into_iter()
            .find(|level| level.as_str().eq_ignore_ascii_case(name))
    }
}

impl std::fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a driver that can choose renders note messages for one model. Decided
/// at the first request that carries a note for the model and kept with the
/// session, so every later request sends the same bytes for the same
/// history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteRender {
    /// A `role: "system"` message where the API allows one there.
    System,
    /// Text blocks in a user message.
    #[default]
    Text,
}

/// What a model accepts that decides how notes reach it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCaps {
    /// Accepts `role: "system"` messages inside the conversation.
    pub system_messages: bool,
    /// Accepts `clear_at` on those messages.
    pub system_clear_at: bool,
}

/// What a provider takes of images, and so what ingest shrinks them to.
///
/// Every harness downsizes before sending: the API downscales a large image
/// anyway, so the bytes would only cost time and money. `max_edge` is the
/// longest side in pixels and `max_bytes` the size ingest aims for.
/// `max_images` and `max_total_bytes` are per request: past them the oldest
/// images in the history go out as placeholders, in one batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageLimits {
    pub max_edge: u32,
    pub max_bytes: u64,
    pub max_images: usize,
    pub max_total_bytes: u64,
}

impl ImageLimits {
    /// 1568 px on the long side (Anthropic resizes anything larger) and
    /// about 500 KB, the figures Claude Code and pi settled on.
    pub const DEFAULT: ImageLimits = ImageLimits {
        max_edge: 1568,
        max_bytes: 500 * 1024,
        max_images: 100,
        max_total_bytes: 20 * 1024 * 1024,
    };
}

impl Default for ImageLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Clone, Debug)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    /// The reply is not over: the model asks for the conversation to be
    /// sent back as it stands so it can go on (a Responses reply that says
    /// `end_turn: false`).
    PauseTurn,
    Other(String),
}
