//! What a submitting client can actually present. No terminal-provided
//! string crosses into instructions.
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Display {
    #[default]
    Ascii,
    Unicode,
    Graphics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Diagrams {
    pub display: Display,
    pub mermaid: bool,
    pub excalidraw: bool,
    pub review: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tmux_blocked: bool,
}

impl Diagrams {
    pub fn scenes(self) -> bool {
        self.excalidraw && self.display == Display::Graphics
    }
}
