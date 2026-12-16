//! Bracketed paste.
//!
//! With bracketed paste on, the terminal delivers pasted text as one event
//! instead of as key presses. That is what keeps a pasted newline from
//! reading as Enter and a pasted `y` from answering an approval prompt. It
//! also means a paste reaches none of the key handlers, so every place that
//! accepts typed text has to accept a paste here.

use super::*;

/// Largest input buffer a paste may produce. Every frame copies the buffer
/// into the Lua panels, so its size is paid per frame; past this a paste is
/// refused rather than left to drag the whole UI down. Text this large
/// belongs in a file.
pub(crate) const MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;

/// Pasted text as the input buffer holds it: `\n` for every line break, tabs
/// kept, every other control character dropped.
///
/// Terminals send CR for the line breaks of a paste, and text copied on
/// Windows carries CRLF. The other control characters have to go because the
/// renderer writes cell contents to the terminal as they are: an ESC left in
/// the buffer would be acted on by the terminal on the next frame.
pub(crate) fn normalize_paste(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                chars.next_if_eq(&'\n');
                out.push('\n');
            }
            '\n' | '\t' => out.push(ch),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

/// Pasted text for a one-line field (a filter, a search query, an API key):
/// no line breaks, no control characters, no surrounding whitespace. Copying
/// a value usually drags a trailing newline along.
pub(crate) fn single_line_paste(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

impl TuiRuntime {
    /// Put pasted text into whichever text field has the keyboard. Never
    /// submits, whatever the text contains.
    pub(crate) async fn handle_paste(&mut self, pasted: &str) -> Result<()> {
        self.surface.recap.activity(std::time::Instant::now());
        // A paste is not part of a key sequence: drop any half-typed chord.
        self.reset_chord();
        if self.diagrams_open() {
            self.diagram_paste(pasted);
            return Ok(());
        }
        // The active `input` node of the window or panel with the keys. A
        // paste lands where typing would, and typing reaches a focused field
        // before the child-view branch below. A Lua overlay parks the fields
        // as it does for keys; `field_owner_with_keys` already parks while an
        // approval, a question or a native overlay owns input. A nodes-mode
        // picker hosted by the window with the keys takes the paste, as it
        // takes keys.
        if let Some(index) = self.hosted_picker_with_keys() {
            self.picker_paste(index, pasted);
            return Ok(());
        }
        if !self.lua_overlay_open() && self.field_paste(pasted).await? {
            return Ok(());
        }
        if self.snapshot.observation.is_some() && self.surface.mode != "search" {
            // Text for the child: a steer or a resume carries no picture, so
            // pictures and paths stay the main session's.
            self.release_capturing_panel();
            let text = normalize_paste(pasted);
            if self.surface.input.text.len() + text.len() <= MAX_INPUT_BYTES {
                self.insert_into_input(&text);
            }
            return Ok(());
        }

        // The checks follow `handle_key`, so a paste lands where typing would.
        if self.lua_overlay_open() {
            self.lua_overlay_paste(pasted);
            return Ok(());
        }
        // A modal window with focus and no field: the paste goes nowhere
        // rather than into the input under it.
        if self.focused_window_is_modal() {
            return Ok(());
        }
        if self.surface.mode == "search" {
            self.surface
                .search_input
                .push_str(&single_line_paste(pasted));
            self.search_input_changed();
            return Ok(());
        }
        // The feedback for a plan is a text field of the approval card.
        if let Some(feedback) = self.surface.approval_feedback.as_mut() {
            feedback.push_str(&normalize_paste(pasted));
            return Ok(());
        }
        match self.surface.mode.as_str() {
            // No text field here. These modes read single keys as answers
            // (allow, deny, copy), and pasted text must not be one.
            "approval" | "codeblock" => return Ok(()),
            // Navigating the transcript: a paste is meant for the message,
            // so go back to it.
            "normal" => {
                self.surface.mode = "insert".to_string();
                self.surface.focus = None;
            }
            _ => {}
        }

        // A copied picture arrives as a paste with no text, and a dragged
        // file as a path: both attach the image.
        if pasted.trim().is_empty() && self.paste_image_if_clipboard_has_one().await {
            return Ok(());
        }
        if self.paste_image_path(pasted) {
            return Ok(());
        }

        let text = normalize_paste(pasted);
        // A paste is typed text: a panel that holds the keys for its chords
        // gives them back, as typing does.
        self.release_capturing_panel();
        let after = self.surface.input.text.len() + text.len();
        if after > MAX_INPUT_BYTES {
            use rb_ipc::TranscriptMessage;
            self.snapshot
                .transcript
                .messages
                .push(TranscriptMessage::system_text(format!(
                    "paste not inserted: the message would be {:.1} MB (limit {} MB). \
                     Save the text to a file and mention it with @path.",
                    after as f64 / (1024.0 * 1024.0),
                    MAX_INPUT_BYTES / (1024 * 1024),
                )));
            return Ok(());
        }
        self.insert_into_input(&text);
        self.surface.autocomplete_selected = 0;
        // The paste may have completed a `/command `: fetch its argument
        // values now, as typing the same text would have.
        self.ensure_arg_completion_data().await
    }

    /// Insert `text` at the input cursor and leave the cursor after it.
    pub(super) fn insert_into_input(&mut self, text: &str) {
        let input = &mut self.surface.input;
        let cursor = input.text.floor_char_boundary(input.cursor);
        input.text.insert_str(cursor, text);
        input.cursor = cursor + text.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_paste_keeps_tabs_and_drops_other_control_characters() {
        // ESC would be run by the terminal when the buffer is drawn; BEL, NUL,
        // DEL and the C1 range cannot be shown either. Tabs are content.
        assert_eq!(
            normalize_paste("a\tb\u{1b}[31mc\u{7}d\0e\u{7f}f\u{9b}g"),
            "a\tb[31mcdefg"
        );
        assert_eq!(normalize_paste("\r\n\r\r\n"), "\n\n\n");
        assert_eq!(normalize_paste("héllo 👋 日本語"), "héllo 👋 日本語");
        assert_eq!(normalize_paste(""), "");
    }

    #[test]
    fn single_line_paste_strips_line_breaks_and_padding() {
        assert_eq!(single_line_paste("  sk-abc123\r\n"), "sk-abc123");
        assert_eq!(single_line_paste("gpt\n-5.4"), "gpt-5.4");
        assert_eq!(single_line_paste("two words"), "two words");
        assert_eq!(single_line_paste("\u{1b}\n"), "");
    }
}
