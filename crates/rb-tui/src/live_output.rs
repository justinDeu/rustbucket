//! The live tail of a running tool call.
//!
//! `ToolOutputDelta` events carry raw command output: ANSI colour codes,
//! carriage-return progress bars, tabs, a UTF-8 sequence split across two
//! deltas. This module turns that stream into the last few clean lines the
//! tool card shows. The daemon sends text, the TUI decides how it looks.

use serde::{Deserialize, Serialize};

/// Lines of tail the card keeps. The card draws the last few of them.
pub const LIVE_TAIL_LINES: usize = 12;

/// Longest line kept, in characters. A minified bundle on one line must not
/// grow the snapshot without bound.
const MAX_LINE_CHARS: usize = 400;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Escape {
    #[default]
    None,
    /// After ESC, before the byte that says what kind of sequence this is.
    Start,
    /// Inside `ESC [ ... final`.
    Csi,
    /// Inside `ESC ] ... BEL` or `ESC ] ... ESC \`.
    Osc,
    /// Inside an OSC, just after an ESC: a `\` ends it.
    OscStringTerminator,
}

/// The tail of one running call.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LiveOutput {
    pub tool_use_id: String,
    /// Finished lines, oldest first, at most [`LIVE_TAIL_LINES`].
    pub lines: Vec<String>,
    /// The line the command is still writing.
    pub partial: String,
    /// The daemon dropped output because the command outran the feed, so the
    /// lines are the newest, not all of them.
    pub skipped: bool,
    #[serde(skip)]
    escape: Escape,
    /// A bare `\r` was seen: the next printable character starts the line
    /// over, the way a terminal rewrites a progress bar.
    #[serde(skip)]
    return_pending: bool,
}

impl LiveOutput {
    pub fn new(tool_use_id: impl Into<String>) -> Self {
        Self {
            tool_use_id: tool_use_id.into(),
            ..Self::default()
        }
    }

    /// Feed one delta.
    pub fn push(&mut self, text: &str, skipped_bytes: u64) {
        if skipped_bytes > 0 {
            self.skipped = true;
            // The text after a gap starts at an arbitrary point.
            self.partial.clear();
            self.return_pending = false;
            self.escape = Escape::None;
        }
        for ch in text.chars() {
            self.push_char(ch);
        }
    }

    fn push_char(&mut self, ch: char) {
        match self.escape {
            Escape::None => {}
            Escape::Start => {
                self.escape = match ch {
                    '[' => Escape::Csi,
                    ']' => Escape::Osc,
                    // A two-character sequence such as ESC 7 or ESC (B ends
                    // here, close enough: the next character prints.
                    _ => Escape::None,
                };
                return;
            }
            Escape::Csi => {
                // Parameter and intermediate bytes run until a final byte.
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    self.escape = Escape::None;
                }
                return;
            }
            Escape::Osc => {
                self.escape = match ch {
                    '\u{07}' => Escape::None,
                    '\u{1b}' => Escape::OscStringTerminator,
                    _ => Escape::Osc,
                };
                return;
            }
            Escape::OscStringTerminator => {
                self.escape = if ch == '\\' {
                    Escape::None
                } else {
                    Escape::Osc
                };
                return;
            }
        }
        match ch {
            '\u{1b}' => self.escape = Escape::Start,
            '\n' => {
                self.return_pending = false;
                self.finish_line();
            }
            '\r' => self.return_pending = true,
            '\t' => self.push_printable("    "),
            c if c.is_control() => {}
            c => {
                let mut buf = [0u8; 4];
                self.push_printable(c.encode_utf8(&mut buf));
            }
        }
    }

    fn push_printable(&mut self, text: &str) {
        if self.return_pending {
            self.return_pending = false;
            self.partial.clear();
        }
        if self.partial.chars().count() < MAX_LINE_CHARS {
            self.partial.push_str(text);
        }
    }

    fn finish_line(&mut self) {
        let line = std::mem::take(&mut self.partial);
        self.lines.push(line);
        if self.lines.len() > LIVE_TAIL_LINES {
            self.lines.remove(0);
        }
    }

    /// The lines to draw: the finished ones, then the one in progress.
    pub fn display_lines(&self) -> Vec<&str> {
        let mut lines: Vec<&str> = self.lines.iter().map(String::as_str).collect();
        if !self.partial.is_empty() {
            lines.push(&self.partial);
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fed(chunks: &[&str]) -> LiveOutput {
        let mut live = LiveOutput::new("t");
        for chunk in chunks {
            live.push(chunk, 0);
        }
        live
    }

    #[test]
    fn lines_and_the_unfinished_line_are_kept() {
        let live = fed(&["one\ntwo\nthr", "ee"]);
        assert_eq!(live.display_lines(), vec!["one", "two", "three"]);
    }

    #[test]
    fn only_the_newest_lines_stay() {
        let text: String = (0..100).map(|i| format!("l{i}\n")).collect();
        let live = fed(&[&text]);
        assert_eq!(live.lines.len(), LIVE_TAIL_LINES);
        assert_eq!(live.lines.last().map(String::as_str), Some("l99"));
        assert_eq!(live.lines.first().map(String::as_str), Some("l88"));
    }

    #[test]
    fn ansi_colour_and_cursor_codes_are_dropped() {
        let live = fed(&["\u{1b}[1;32mok\u{1b}[0m done\u{1b}[2K\n"]);
        assert_eq!(live.display_lines(), vec!["ok done"]);
    }

    #[test]
    fn an_escape_sequence_split_across_deltas_is_dropped_whole() {
        let live = fed(&["a\u{1b}", "[3", "1mb\n"]);
        assert_eq!(live.display_lines(), vec!["ab"]);
    }

    #[test]
    fn an_osc_title_is_dropped() {
        let live = fed(&[
            "\u{1b}]0;title\u{07}text\n",
            "\u{1b}]8;;http://x\u{1b}\\link\n",
        ]);
        assert_eq!(live.display_lines(), vec!["text", "link"]);
    }

    #[test]
    fn a_carriage_return_rewrites_the_line_like_a_progress_bar() {
        let live = fed(&["10%\r50%\r100%"]);
        assert_eq!(live.display_lines(), vec!["100%"]);
    }

    #[test]
    fn crlf_is_a_plain_newline_even_split_across_deltas() {
        let live = fed(&["one\r", "\ntwo\r\n"]);
        assert_eq!(live.display_lines(), vec!["one", "two"]);
    }

    #[test]
    fn tabs_become_spaces_and_other_controls_vanish() {
        let live = fed(&["a\tb\u{7}\u{8}c\n"]);
        assert_eq!(live.display_lines(), vec!["a    bc"]);
    }

    #[test]
    fn a_gap_marks_the_tail_and_drops_the_torn_line() {
        let mut live = fed(&["first\npart"]);
        live.push("tail of something\n", 4096);
        assert!(live.skipped);
        assert_eq!(live.display_lines(), vec!["first", "tail of something"]);
    }

    #[test]
    fn one_enormous_line_stays_bounded() {
        let live = fed(&[&"x".repeat(100_000)]);
        assert!(live.partial.chars().count() <= MAX_LINE_CHARS + 4);
    }
}
