//! Terminal recovery and startup diagnostic helpers.
//!
//! If UI Lua fails before the first frame, rustbucket restores the terminal,
//! prints diagnostics, and exits non-zero. There is no fallback TUI.

use std::fmt;

// ---------------------------------------------------------------------------
// Startup error formatting
// ---------------------------------------------------------------------------

/// A structured startup error with optional source information.
#[derive(Clone, Debug)]
pub struct StartupError {
    pub message: String,
    pub source_path: Option<String>,
    pub source_line: Option<u32>,
    pub registry_id: Option<String>,
    pub lua_stack: Option<String>,
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UI config failed")?;
        if let Some(path) = &self.source_path {
            write!(f, " in {path}")?;
            if let Some(line) = self.source_line {
                write!(f, ":{line}")?;
            }
        }
        write!(f, ": {}", self.message)?;
        if let Some(id) = &self.registry_id {
            write!(f, " (registry: {id})")?;
        }
        if let Some(stack) = &self.lua_stack {
            write!(f, "\n{stack}")?;
        }
        Ok(())
    }
}
impl std::error::Error for StartupError {}

/// Print a startup error to stderr and return exit code 1.
pub fn print_startup_error(err: &StartupError) -> i32 {
    eprintln!("{err}");
    1
}

// ---------------------------------------------------------------------------
// Component error node
// ---------------------------------------------------------------------------

/// Build a compact error render node for a failed component.
pub fn component_error_node(renderer_id: &str, error: &str) -> crate::render_tree::RenderNode {
    use crate::render_tree::*;

    RenderNode::Card(CardNode {
        id: None,
        title_pos: Default::default(),
        footer_pos: Default::default(),
        padding: Default::default(),
        footer: None,
        footer_style: None,
        border: None,
        title_style: None,
        title: Some(format!("⚠ renderer error: {renderer_id}")),
        style: Some("error".into()),
        children: vec![RenderNode::Text(TextNode {
            fg: None,
            bg: None,
            id: None,
            text: truncate_error(error, 200),
            style: Some("error".into()),
            min_width: None,
            caret: false,
        })],
    })
}

/// Build a JSON summary node for unknown content blocks.
pub fn unknown_block_node(summary: Option<&str>, raw_json: &str) -> crate::render_tree::RenderNode {
    use crate::render_tree::*;

    if let Some(summary) = summary {
        RenderNode::Card(CardNode {
            id: None,
            title_pos: Default::default(),
            footer_pos: Default::default(),
            padding: Default::default(),
            footer: None,
            footer_style: None,
            border: None,
            title_style: None,
            title: Some(summary.to_string()),
            style: Some("dim".into()),
            children: vec![RenderNode::Text(TextNode {
                fg: None,
                bg: None,
                id: None,
                text: truncate_error(raw_json, 500),
                style: Some("dim".into()),
                min_width: None,
                caret: false,
            })],
        })
    } else {
        RenderNode::Card(CardNode {
            id: None,
            title_pos: Default::default(),
            footer_pos: Default::default(),
            padding: Default::default(),
            footer: None,
            footer_style: None,
            border: None,
            title_style: None,
            title: Some("unknown content block".into()),
            style: Some("dim".into()),
            children: vec![RenderNode::Json(JsonNode {
                id: None,
                value: serde_json::from_str(raw_json).unwrap_or(serde_json::Value::Null),
                style: Some("dim".into()),
            })],
        })
    }
}

fn truncate_error(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_len).collect();
        out.push('…');
        out
    }
}

// ---------------------------------------------------------------------------
// Terminal restore safety
// ---------------------------------------------------------------------------

/// Safely restore the terminal. Called on startup failure, before the TUI
/// has taken the terminal over, as well as after it has.
pub fn restore_terminal_safely() {
    // Switches off only the modes that were switched on, and is safe to call
    // multiple times and when not in raw mode.
    crate::terminal::restore();
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_error_formats_with_source() {
        let err = StartupError {
            message: "syntax error".into(),
            source_path: Some("~/.config/rustbucket/init.lua".into()),
            source_line: Some(12),
            registry_id: None,
            lua_stack: None,
        };
        let display = format!("{err}");
        assert!(display.contains("UI config failed"));
        assert!(display.contains("init.lua:12"));
        assert!(display.contains("syntax error"));
    }

    #[test]
    fn startup_error_formats_without_source() {
        let err = StartupError {
            message: "failed to load stdlib".into(),
            source_path: None,
            source_line: None,
            registry_id: None,
            lua_stack: None,
        };
        let display = format!("{err}");
        assert!(display.contains("UI config failed: failed to load stdlib"));
    }

    #[test]
    fn component_error_node_builds() {
        let node = component_error_node("content.text", "timeout");
        match node {
            crate::render_tree::RenderNode::Card(card) => {
                assert!(card.title.unwrap().contains("content.text"));
            }
            other => panic!("expected card, got: {other:?}"),
        }
    }

    #[test]
    fn unknown_block_node_with_summary() {
        let node = unknown_block_node(Some("pipeline event"), "{}");
        match node {
            crate::render_tree::RenderNode::Card(card) => {
                assert_eq!(card.title.unwrap(), "pipeline event");
            }
            other => panic!("expected card, got: {other:?}"),
        }
    }

    #[test]
    fn truncate_error_multibyte_at_boundary() {
        // Each CJK char is 3 bytes; max_len=5 lands inside the second char
        // when treated as a byte offset (char boundaries at 0,3,6,...), which
        // used to panic ("byte index is not a char boundary"). The
        // char-counting version returns the first 5 chars plus an ellipsis.
        let s = "日本語テスト"; // 6 chars, 18 bytes
        let out = truncate_error(s, 5);
        assert_eq!(out, "日本語テス…");
    }

    #[test]
    fn truncate_error_keeps_short_string_verbatim() {
        // At or under the char limit the string is returned verbatim with no
        // ellipsis. ("café" is 4 chars / 5 bytes; slicing at byte 4 would also
        // split the trailing é.)
        let s = "café";
        assert_eq!(truncate_error(s, 4), "café");
        assert_eq!(truncate_error(s, 10), "café");
    }
}
