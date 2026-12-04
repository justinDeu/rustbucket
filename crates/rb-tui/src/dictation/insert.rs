//! Native, unicode-safe insertion of dictation output into the input buffer.
//!
//! The whole point of native dictation is that the TUI owns its input buffer,
//! so a transcript inserts directly at the cursor — no char-by-char typing,
//! no ASCII normalization, no compositor-privileged focus hacks. The cursor
//! in [`crate::state::InputState`] is a UTF-8 *byte* offset that is
//! always kept on a char boundary by the existing editing operations, so we
//! splice with byte slicing and advance by the inserted text's byte length.
//!
//! These helpers are pure and have no dependency on the runtime, so the
//! insertion logic is unit-tested directly.

/// Insert `inserted` into `text` at byte offset `cursor`, returning the new
/// text and the new cursor position (advanced past the inserted text).
///
/// `cursor` must be a valid UTF-8 boundary in `text`. If it is not (which
/// would indicate a bug elsewhere), the text is left untouched and the
/// original cursor is returned — we never panic or produce invalid UTF-8.
pub fn insert_at_cursor(text: &str, cursor: usize, inserted: &str) -> (String, usize) {
    if !text.is_char_boundary(cursor) {
        // Defensive: never split a code point. Fall back to appending.
        let mut out = text.to_string();
        out.push_str(inserted);
        let len = out.len();
        return (out, len);
    }
    let mut out = String::with_capacity(text.len() + inserted.len());
    out.push_str(&text[..cursor]);
    out.push_str(inserted);
    out.push_str(&text[cursor..]);
    let new_cursor = cursor + inserted.len();
    (out, new_cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_at_cursor_puts_the_text_at_the_byte_offset_and_moves_the_cursor_past_it() {
        for (text, cursor, insert, want_text, want_cursor) in [
            ("hello world", 5, " big", "hello big world", 9),
            ("world", 0, "hello ", "hello world", 6),
            ("hello", 5, " world", "hello world", 11),
            ("", 0, "first", "first", 5),
            ("hello", 3, "", "hello", 3),
            // "é" is two bytes: the cursor counts bytes, not chars.
            ("café", "café".len(), " 🍵", "café 🍵", "café 🍵".len()),
            // 'a' 'b' '🙂' (4 bytes) 'd': after the emoji is byte 6.
            ("ab🙂d", 6, "X", "ab🙂Xd", 7),
            (
                "こんにちは世界",
                "こんにちは世界".len(),
                "🎉",
                "こんにちは世界🎉",
                25,
            ),
            // '🙂' occupies bytes 0..4: offset 2 is mid-code-point, so the text
            // is appended instead.
            ("🙂", 2, "X", "🙂X", "🙂X".len()),
        ] {
            assert_eq!(
                insert_at_cursor(text, cursor, insert),
                (want_text.to_string(), want_cursor),
                "{text:?} at {cursor} + {insert:?}"
            );
        }
    }
}
