//! Final composed terminal frames. This is a DTO, not permission to capture a live UI.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiFrame {
    pub instance_id: u64,
    pub frame_id: u64,
    pub action_id: u64,
    pub width: u16,
    pub height: u16,
    /// Row-major final backend cells, including wide-character continuation cells.
    pub cells: Vec<UiCell>,
    pub cursor: Option<UiCursor>,
    /// Paint order; rectangles are recorded at the actual draw sites, not re-solved.
    pub regions: Vec<UiRegion>,
    pub state: UiFrameState,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiCell {
    pub symbol: String,
    /// Ratatui color names (including Indexed(n) and Rgb(r, g, b)).
    pub fg: String,
    pub bg: String,
    pub underline_color: String,
    pub modifiers: u16,
    pub skip: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiCursor {
    pub x: u16,
    pub y: u16,
    /// The terminal cursor shape the frame asked for (`block`, `bar`,
    /// `underline`), or absent when the frame left the terminal's own
    /// default in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiRegion {
    pub kind: String,
    pub id: String,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Deliberately allowlisted presentation state, not a session snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiFrameState {
    pub mode: String,
    pub focus: Option<String>,
    pub hidden_panels: Vec<String>,
    pub modals: Vec<String>,
}
