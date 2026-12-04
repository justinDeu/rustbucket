//! Soft-wrap layout for the input buffer.
//!
//! The input panel is a Lua script, but laying the buffer out is work in
//! proportion to the whole buffer, and after a large paste that is megabytes
//! per frame: more than a Lua panel can do inside its render deadline. The
//! wrap runs here instead. `rb.ui.input.layout` hands the panel the rows in
//! view, and the runtime moves the cursor up and down over the same rows, so
//! the panel and the cursor cannot disagree about where a line breaks.
//!
//! Widths are measured per grapheme cluster with the same `unicode-width`
//! ratatui draws with, so a column here is a cell on screen.

use std::borrow::Cow;
use std::collections::BTreeMap;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The states the input box can be in, the first that holds: `dictation`,
/// `search`, `observe`, `queued` (busy with queued messages), `busy`, `idle`.
/// `plan` is a flag on top of the state, not a state of its own.
pub const INPUT_STATES: &[&str] = &["dictation", "search", "observe", "queued", "busy", "idle"];

/// The `rb.opt.ui.input` options the runtime needs for geometry and the
/// terminal cursor. The file `runtime/ui/options/input.json` declares them
/// (and the text options the panel reads through `rb.ui.surface.opt`); these
/// defaults are the same values, folded in [`crate::lua::config`] when a
/// file sets any of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputOptions {
    pub border: String,
    pub prompt: String,
    pub footer_hints: bool,
    pub footer_style: String,
    pub frame: InputFrame,
    pub padding: InputPadding,
    pub states: BTreeMap<String, InputStateOptions>,
    pub cursor: InputCursor,
}

/// The geometry keys one state may override on top of the base. The text
/// keys (`title`, `footer`) are the panel's alone; the runtime never draws
/// them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputStateOptions {
    pub border: Option<String>,
    pub prompt: Option<String>,
}

/// The terminal cursor shapes, like `guicursor`: the input's shape by mode,
/// the pickers' own, and whether the shape blinks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputCursor {
    pub insert: crate::terminal::CursorShape,
    pub normal: crate::terminal::CursorShape,
    pub search: crate::terminal::CursorShape,
    pub picker: crate::terminal::CursorShape,
    pub blink: bool,
}

impl Default for InputCursor {
    fn default() -> Self {
        use crate::terminal::CursorShape;
        Self {
            insert: CursorShape::Bar,
            normal: CursorShape::Block,
            search: CursorShape::Bar,
            picker: CursorShape::Bar,
            blink: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputFrame {
    pub left: String,
    pub right: String,
    pub top: String,
    pub bottom: String,
    pub style: String,
}

impl Default for InputFrame {
    fn default() -> Self {
        Self {
            left: String::new(),
            right: String::new(),
            top: String::new(),
            bottom: String::new(),
            style: "ui.input.prompt".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputPadding {
    pub left: u16,
    pub right: u16,
    pub top: u16,
    pub bottom: u16,
}

impl Default for InputOptions {
    fn default() -> Self {
        Self {
            border: "rounded".into(),
            prompt: "❯".into(),
            footer_hints: true,
            footer_style: "ui.input.footer".into(),
            frame: InputFrame::default(),
            padding: InputPadding::default(),
            states: BTreeMap::new(),
            cursor: InputCursor::default(),
        }
    }
}

impl InputOptions {
    /// The options `state` draws with, `plan` last: the state's entries
    /// merged over the base, then `plan`'s over those. Keys a state does not
    /// set keep the base.
    pub fn merged(&self, state: &str, plan: bool) -> Self {
        let mut merged = self.clone();
        let mut overlay = |key: &str| {
            if let Some(entry) = self.states.get(key) {
                if let Some(border) = &entry.border {
                    merged.border = border.clone();
                }
                if let Some(prompt) = &entry.prompt {
                    merged.prompt = prompt.clone();
                }
            }
        };
        overlay(state);
        if plan {
            overlay("plan");
        }
        merged
    }
}

/// Insets and wrapping contract shared by measurement, movement and Lua drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub left: u16,
    pub right: u16,
    pub top: u16,
    pub bottom: u16,
    pub prefix_width: usize,
    pub content_width: usize,
}

pub fn geometry(panel_width: u16, options: &InputOptions) -> Geometry {
    let (left, right, top, bottom) = match options.border.as_str() {
        "none" => (0, 0, 0, 0),
        "horizontal" => (0, 0, 1, 1),
        "custom" => (
            options.frame.left.width() as u16,
            options.frame.right.width() as u16,
            u16::from(!options.frame.top.is_empty()),
            u16::from(!options.frame.bottom.is_empty()),
        ),
        _ => (1, 1, 1, 1),
    };
    let left = left + options.padding.left;
    let right = right + options.padding.right;
    let top = top + options.padding.top;
    // Hints occupy a real row only when requested; no invisible border rows.
    let bottom = bottom.max(u16::from(options.footer_hints)) + options.padding.bottom;
    let interior = usize::from(panel_width.saturating_sub(left.saturating_add(right)));
    let wanted_prefix = if options.prompt.is_empty() {
        0
    } else {
        options.prompt.width() + 1
    };
    let prefix_width = wanted_prefix.min(interior.saturating_sub(1));
    Geometry {
        left,
        right,
        top,
        bottom,
        prefix_width,
        content_width: interior.saturating_sub(prefix_width + 1).max(1),
    }
}

/// Tab stops sit every four cells, as in the transcript.
const TAB_STOP: usize = 4;

/// One visual row: `text[start..end]`. The line break, or the space a wrap
/// consumed, belongs to no row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub start: usize,
    pub end: usize,
    /// Zero-based index of the logical line the row is part of.
    pub line: usize,
}

/// Wrap `text` to `width` cells. Lines break at the last space that fits, or
/// inside a word that is wider than a row. Always returns at least one row.
pub fn wrap(text: &str, width: usize) -> Vec<Row> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut start = 0;
    let mut line = 0;
    loop {
        let end = text[start..].find('\n').map_or(text.len(), |i| start + i);
        let body = &text[start..end];
        let mut push = |from: usize, to: usize| {
            rows.push(Row {
                start: start + from,
                end: start + to,
                line,
            })
        };
        // A pasted log or source file is mostly ASCII, and segmenting text
        // into graphemes is the expensive part of a wrap, so ASCII lines skip
        // it: every ASCII byte is a grapheme of its own.
        if !body.is_ascii() {
            wrap_graphemes(body, width, |rest| rest.grapheme_indices(true), &mut push);
        } else if body.as_bytes().contains(&b'\t') {
            wrap_graphemes(body, width, ascii_graphemes, &mut push);
        } else {
            // No tabs either: a byte is a cell, and the line wraps by
            // arithmetic. A control byte draws nothing, so counting it as a
            // cell only breaks its row a little early.
            wrap_ascii(body.as_bytes(), width, &mut push);
        }
        if end == text.len() {
            return rows;
        }
        start = end + 1;
        line += 1;
    }
}

fn wrap_ascii(body: &[u8], width: usize, push: &mut impl FnMut(usize, usize)) {
    let mut pos = 0;
    while body.len() - pos > width {
        // `fit` is the first byte that does not fit on this row.
        let fit = pos + width;
        if body[fit] == b' ' {
            // The row is exactly full and a space follows: break on it.
            push(pos, fit);
            pos = fit + 1;
        } else if let Some(space) = body[pos..fit].iter().rposition(|&b| b == b' ') {
            push(pos, pos + space);
            pos += space + 1;
        } else {
            push(pos, fit);
            pos = fit;
        }
    }
    push(pos, body.len());
}

/// The graphemes of ASCII text with their offsets: each byte is one.
fn ascii_graphemes(text: &str) -> impl Iterator<Item = (usize, &str)> {
    (0..text.len()).map(move |i| (i, &text[i..=i]))
}

/// Wrap one line, measuring each grapheme. `graphemes` yields the graphemes
/// of the rest of the line with their offsets into it.
fn wrap_graphemes<'a, I>(
    body: &'a str,
    width: usize,
    graphemes: impl Fn(&'a str) -> I,
    push: &mut impl FnMut(usize, usize),
) where
    I: Iterator<Item = (usize, &'a str)>,
{
    let mut pos = 0;
    loop {
        let mut col = 0;
        // End of the graphemes that fit, the last space among them, and the
        // grapheme that did not fit.
        let mut fit = pos;
        let mut last_space = None;
        let mut overflow = None;
        for (offset, grapheme) in graphemes(&body[pos..]) {
            let cells = cell_width(grapheme, col);
            if col + cells > width {
                overflow = Some(grapheme);
                break;
            }
            col += cells;
            if grapheme == " " {
                last_space = Some(pos + offset);
            }
            fit = pos + offset + grapheme.len();
        }
        let Some(overflow) = overflow else {
            push(pos, body.len());
            return;
        };
        if fit == pos {
            // Not even one grapheme fits, such as a wide character in a
            // one-cell column. Take it anyway so the wrap advances.
            fit += overflow.len();
            push(pos, fit);
            if fit == body.len() {
                return;
            }
            pos = fit;
        } else if overflow == " " {
            push(pos, fit);
            pos = fit + 1;
        } else if let Some(space) = last_space {
            push(pos, space);
            pos = space + 1;
        } else {
            push(pos, fit);
            pos = fit;
        }
    }
}

/// Cells a grapheme takes when drawn at column `col`.
fn cell_width(grapheme: &str, col: usize) -> usize {
    match grapheme.as_bytes() {
        [b'\t'] => TAB_STOP - col % TAB_STOP,
        [b' '..=b'~'] => 1,
        // Never drawn: see `draw`.
        _ if grapheme.starts_with(char::is_control) => 0,
        _ => grapheme.width(),
    }
}

/// Append what a grapheme draws at column `col`, and return the cells it
/// took. A tab draws spaces up to its stop. Any other control character
/// draws nothing: the renderer writes cell contents to the terminal as they
/// are, and a control character there would be acted on, not shown.
fn draw(grapheme: &str, col: usize, out: &mut String) -> usize {
    let cells = cell_width(grapheme, col);
    if grapheme == "\t" {
        out.extend(std::iter::repeat_n(' ', cells));
    } else if !grapheme.starts_with(char::is_control) {
        out.push_str(grapheme);
    }
    cells
}

/// The text a row shows.
fn display(row: &str) -> Cow<'_, str> {
    if !row.contains(char::is_control) {
        return Cow::Borrowed(row);
    }
    let mut out = String::with_capacity(row.len());
    let mut col = 0;
    for grapheme in row.graphemes(true) {
        col += draw(grapheme, col, &mut out);
    }
    Cow::Owned(out)
}

/// Index of the row that shows byte offset `cursor`: the last one starting at
/// or before it. At a wrap point the offset belongs to the row that follows.
fn row_of(rows: &[Row], cursor: usize) -> usize {
    rows.partition_point(|row| row.start <= cursor)
        .saturating_sub(1)
}

/// Zero-based index of the visual row `cursor` is on, among `rows`.
pub fn cursor_row(text: &str, rows: &[Row], cursor: usize) -> usize {
    row_of(rows, clamp_cursor(text, cursor))
}

/// Column of byte offset `offset` within `row`: the cells drawn before the
/// grapheme the offset falls in.
fn column_at(row: &str, offset: usize) -> usize {
    let mut col = 0;
    for (start, grapheme) in row.grapheme_indices(true) {
        if offset < start + grapheme.len() {
            break;
        }
        col += cell_width(grapheme, col);
    }
    col
}

/// Byte offset within `row` of the grapheme drawn over column `target`.
///
/// Past the end of the row the answer is the row's end, unless the row is
/// `hard_wrapped`: its end is then the start of the next row, so the last
/// grapheme is as far right as an offset can sit and still be on this row.
fn offset_at_column(row: &str, target: usize, hard_wrapped: bool) -> usize {
    let mut col = 0;
    let mut last = 0;
    for (start, grapheme) in row.grapheme_indices(true) {
        let cells = cell_width(grapheme, col);
        if target < col + cells {
            return start;
        }
        col += cells;
        last = start;
    }
    if hard_wrapped { last } else { row.len() }
}

/// Largest char boundary at or below `cursor`.
fn clamp_cursor(text: &str, cursor: usize) -> usize {
    text.floor_char_boundary(cursor.min(text.len()))
}

/// Move `cursor` by `delta` visual rows, keeping its column. `rows` is the
/// wrap of `text`. `None` when there is no such row, which the input uses to
/// fall through to history.
pub fn move_vertical(text: &str, rows: &[Row], cursor: usize, delta: isize) -> Option<usize> {
    let cursor = clamp_cursor(text, cursor);
    if delta == 0 {
        return Some(cursor);
    }
    let from = row_of(rows, cursor);
    let to = from
        .checked_add_signed(delta)
        .filter(|&row| row < rows.len())?;
    let source = rows[from];
    let col = column_at(&text[source.start..source.end], cursor - source.start);
    let target = rows[to];
    let hard_wrapped = rows
        .get(to + 1)
        .is_some_and(|next| next.start == target.end);
    Some(target.start + offset_at_column(&text[target.start..target.end], col, hard_wrapped))
}

/// What the input panel draws: the rows in view and where the cursor sits.
/// Row and line indexes are zero-based.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    /// Text of each visible row, top to bottom.
    pub rows: Vec<String>,
    /// Index of `rows[0]` among all rows.
    pub first: usize,
    /// Rows in the whole buffer.
    pub total: usize,
    /// Logical lines in the whole buffer.
    pub lines: usize,
    pub cursor_row: usize,
    pub cursor_line: usize,
    /// Cells between the start of the cursor's row and the cursor.
    pub cursor_col: usize,
    /// The cursor's row, split around the cell the cursor is on.
    pub before: String,
    pub at: String,
    pub after: String,
    /// When a selection is on screen, each visible row as `(text, selected)`
    /// pieces in draw order, `rows`-indexed. `None` when no selection shows:
    /// the panel then draws `rows` and the cursor split.
    pub spans: Option<Vec<Vec<(String, bool)>>>,
}

/// Lay out a window of `height` rows around the cursor. `rows` is
/// `wrap(text, width)`; `cursor` is a byte offset into `text`. `selection`,
/// ordered byte offsets, marks what the panel highlights.
pub fn view(
    text: &str,
    rows: &[Row],
    cursor: usize,
    height: usize,
    selection: Option<(usize, usize)>,
) -> View {
    let cursor = clamp_cursor(text, cursor);
    let cursor_row = row_of(rows, cursor);
    let total = rows.len();
    let height = height.max(1);
    // The window follows the cursor, which sits mid-window unless the window
    // is pinned to the top or the bottom of the buffer.
    let first = if height >= total {
        0
    } else {
        cursor_row.saturating_sub(height / 2).min(total - height)
    };
    let last = (first + height).min(total);

    let row = rows[cursor_row];
    let (mut before, mut at, mut after) = (String::new(), String::new(), String::new());
    let mut col = 0;
    let mut cursor_col = None;
    let offset = cursor - row.start;
    for (start, grapheme) in text[row.start..row.end].grapheme_indices(true) {
        if cursor_col.is_some() {
            col += draw(grapheme, col, &mut after);
        } else if offset < start + grapheme.len() {
            cursor_col = Some(col);
            if grapheme == "\t" {
                // The cursor takes the first cell of the tab.
                let cells = cell_width(grapheme, col);
                at.push(' ');
                after.extend(std::iter::repeat_n(' ', cells - 1));
                col += cells;
            } else {
                col += draw(grapheme, col, &mut at);
            }
        } else {
            col += draw(grapheme, col, &mut before);
        }
    }
    if at.is_empty() {
        // Past the end of the row, or on something that draws nothing.
        at.push(' ');
    }

    // The selection, drawn over the rows it touches. Off screen it is not
    // the panel's business.
    let spans = selection.and_then(|(start, stop)| {
        let (start, stop) = (start.min(text.len()), stop.min(text.len()));
        if start == stop || !text.is_char_boundary(start) || !text.is_char_boundary(stop) {
            return None;
        }
        let mut out = Vec::with_capacity(last - first);
        let mut any = false;
        for row in &rows[first..last] {
            let pieces = selection_pieces(text, *row, start, stop, &mut any);
            out.push(pieces);
        }
        any.then_some(out)
    });

    View {
        rows: rows[first..last]
            .iter()
            .map(|r| display(&text[r.start..r.end]).into_owned())
            .collect(),
        first,
        total,
        lines: rows[total - 1].line + 1,
        cursor_row,
        cursor_line: row.line,
        cursor_col: cursor_col.unwrap_or(col),
        before,
        at,
        after,
        spans,
    }
}

/// One row of a selection, as `(text, selected)` pieces. `any` says whether
/// a piece anywhere landed inside the selection, so the caller can keep the
/// whole view plain when none did.
fn selection_pieces(
    text: &str,
    row: Row,
    start: usize,
    stop: usize,
    any: &mut bool,
) -> Vec<(String, bool)> {
    let mut pieces = Vec::new();
    let mut current = (String::new(), false);
    let mut col = 0;
    for (rel, grapheme) in text[row.start..row.end].grapheme_indices(true) {
        let from = row.start + rel;
        let to = from + grapheme.len();
        let selected = to > start && from < stop;
        if selected {
            *any = true;
        }
        if selected != current.1 && !current.0.is_empty() {
            pieces.push(std::mem::replace(&mut current, (String::new(), selected)));
        }
        current.1 = selected;
        col += draw(grapheme, col, &mut current.0);
    }
    if !current.0.is_empty() {
        pieces.push(current);
    }
    pieces
}

/// The last wrap, kept so that drawing a frame or moving the cursor does not
/// wrap again while the buffer and the width stay the same. Comparing the
/// buffer is one pass at memory speed; wrapping it is not.
#[derive(Default)]
pub struct WrapCache {
    text: String,
    width: usize,
    rows: Vec<Row>,
}

impl WrapCache {
    pub fn rows(&mut self, text: &str, width: usize) -> &[Row] {
        // `wrap` never returns an empty list, so empty means nothing cached.
        if self.rows.is_empty() || self.width != width || self.text != text {
            self.rows = wrap(text, width);
            self.text.clear();
            self.text.push_str(text);
            self.width = width;
        }
        &self.rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_row_counts_wrapped_and_logical_rows() {
        let text = "aaaaa bbbbb\ncc";
        let rows = wrap(text, 5);
        assert_eq!(rows.len(), 3);
        let at = |cursor| cursor_row(text, &rows, cursor);
        assert_eq!(at(0), 0);
        assert_eq!(at(5), 0, "the end of a row is on that row");
        assert_eq!(at(6), 1);
        assert_eq!(at(12), 2);
        assert_eq!(at(text.len()), 2);
        assert_eq!(at(1000), 2, "past the end is the last row");
        assert_eq!(cursor_row("", &wrap("", 5), 0), 0);
    }

    #[test]
    fn content_width_matches_prompt_borders_and_narrow_fallback() {
        let content_width = |width, border: &str, prompt: &str| {
            geometry(
                width,
                &InputOptions {
                    border: border.into(),
                    prompt: prompt.into(),
                    ..Default::default()
                },
            )
            .content_width
        };
        assert_eq!(content_width(10, "horizontal", "❯"), 7);
        assert_eq!(content_width(10, "rounded", "❯"), 5);
        assert_eq!(content_width(10, "none", "日本"), 4);
        for width in 0..=3 {
            assert_eq!(content_width(width, "horizontal", "日本"), 1);
            assert_eq!(content_width(width, "rounded", "❯"), 1);
        }
    }

    #[test]
    fn frame_geometry_preserves_unicode_wrap_and_has_no_phantom_rows() {
        let mut options = InputOptions {
            border: "none".into(),
            prompt: String::new(),
            footer_hints: false,
            ..Default::default()
        };
        let g = geometry(12, &options);
        assert_eq!(
            (
                g.left,
                g.right,
                g.top,
                g.bottom,
                g.prefix_width,
                g.content_width
            ),
            (0, 0, 0, 0, 0, 11)
        );
        options.border = "custom".into();
        options.frame = InputFrame {
            left: "▌".into(),
            bottom: "▀".into(),
            ..Default::default()
        };
        options.padding = InputPadding {
            left: 1,
            right: 2,
            ..Default::default()
        };
        let g = geometry(12, &options);
        assert_eq!(
            (g.left, g.right, g.top, g.bottom, g.content_width),
            (2, 2, 0, 1, 7)
        );
        let text = "日本e\u{301}語\n日本e\u{301}語日本e\u{301}語";
        let rows = wrap(text, g.content_width);
        let v = view(text, &rows, text.len(), 2, None);
        assert_eq!(rows.len(), 3);
        assert_eq!(v.rows, vec!["日本e\u{301}語", "日本e\u{301}語"]);
        assert_eq!(v.cursor_col, 7);
        assert_eq!(v.first, 1);
        for width in 0..4 {
            assert_eq!(geometry(width, &options).content_width, 1);
        }
        options.frame.left = "界".into();
        assert_eq!(geometry(12, &options).left, 3);
        options.footer_hints = true;
        assert_eq!(geometry(12, &options).bottom, 1);
        options.frame.bottom.clear();
        assert_eq!(geometry(12, &options).bottom, 1);
        options.footer_hints = false;
        assert_eq!(geometry(12, &options).bottom, 0);
        assert_eq!(geometry(12, &InputOptions::default()).top, 1);
        assert_eq!(geometry(12, &options).top, 0);
    }

    /// The text of every row, for asserting on wrap decisions.
    fn wrapped(text: &str, width: usize) -> Vec<&str> {
        wrap(text, width)
            .iter()
            .map(|row| &text[row.start..row.end])
            .collect()
    }

    fn view_of(text: &str, cursor: usize, width: usize, height: usize) -> View {
        view(text, &wrap(text, width), cursor, height, None)
    }

    fn moved(text: &str, cursor: usize, delta: isize, width: usize) -> Option<usize> {
        move_vertical(text, &wrap(text, width), cursor, delta)
    }

    // -- wrap ---------------------------------------------------------------

    #[test]
    fn empty_text_is_one_empty_row() {
        assert_eq!(
            wrap("", 10),
            vec![Row {
                start: 0,
                end: 0,
                line: 0
            }]
        );
    }

    #[test]
    fn newlines_start_rows_and_a_trailing_newline_leaves_an_empty_row() {
        assert_eq!(wrapped("one\ntwo\n", 10), vec!["one", "two", ""]);
        assert_eq!(wrapped("\n\n", 10), vec!["", "", ""]);
        let lines: Vec<usize> = wrap("one\ntwo\n", 10).iter().map(|r| r.line).collect();
        assert_eq!(lines, vec![0, 1, 2]);
    }

    #[test]
    fn long_word_breaks_at_the_width() {
        assert_eq!(wrapped("abcdefghijk", 4), vec!["abcd", "efgh", "ijk"]);
        assert_eq!(wrapped("abcdefgh", 4), vec!["abcd", "efgh"]);
    }

    #[test]
    fn wraps_at_the_last_space_that_fits_and_drops_it() {
        assert_eq!(
            wrapped(
                "jumping from the g in that jumping to the period after mates.",
                20
            ),
            vec![
                "jumping from the g",
                "in that jumping to",
                "the period after",
                "mates."
            ]
        );
    }

    #[test]
    fn a_space_right_after_a_full_row_is_the_break() {
        // The word fills the row exactly. The space that follows must not
        // start the next row, and must not leave an empty row behind.
        assert_eq!(wrapped("abcd efgh", 4), vec!["abcd", "efgh"]);
        assert_eq!(wrapped("ab cd efg", 5), vec!["ab cd", "efg"]);
        // Same decisions on the grapheme path.
        assert_eq!(wrapped("äbcd efgh", 4), vec!["äbcd", "efgh"]);
        assert_eq!(wrapped("äb cd efg", 5), vec!["äb cd", "efg"]);
    }

    #[test]
    fn rows_of_a_wrapped_line_share_its_line_index() {
        let rows = wrap("abcdefgh\nxy", 4);
        let lines: Vec<usize> = rows.iter().map(|r| r.line).collect();
        assert_eq!(lines, vec![0, 0, 1]);
    }

    #[test]
    fn wide_characters_take_two_cells() {
        // Each CJK character is two cells: two fit in a row of four.
        assert_eq!(wrapped("日本語テスト", 4), vec!["日本", "語テ", "スト"]);
        // A two-cell character cannot straddle the edge of a five-cell row.
        assert_eq!(wrapped("a日本語", 5), vec!["a日本", "語"]);
    }

    #[test]
    fn a_grapheme_wider_than_the_row_still_advances() {
        assert_eq!(wrapped("日本", 1), vec!["日", "本"]);
    }

    #[test]
    fn combining_marks_and_joined_emoji_are_one_grapheme() {
        // "e" + combining acute is one cell, not two.
        assert_eq!(
            wrapped("e\u{301}e\u{301}e\u{301}", 2),
            vec!["e\u{301}e\u{301}", "e\u{301}"]
        );
        // A joined family is one two-cell cluster and is never split.
        let family = "👨\u{200d}👩\u{200d}👧";
        let text = format!("{family}{family}");
        assert_eq!(wrapped(&text, 3), vec![family, family]);
    }

    #[test]
    fn tabs_advance_to_the_next_stop() {
        // "a" then a tab reaches column 4; "bcd" fills the row to 7.
        assert_eq!(wrapped("a\tbcdefg", 7), vec!["a\tbcd", "efg"]);
        assert_eq!(view_of("a\tb", 0, 20, 1).rows, vec!["a   b"]);
        assert_eq!(view_of("\tb", 0, 20, 1).rows, vec!["    b"]);
    }

    #[test]
    fn tabbed_ascii_lines_wrap_like_the_grapheme_path() {
        // ASCII lines with tabs are measured byte by byte. One two-byte
        // letter of the same width sends the same line down the grapheme
        // path, and both must break at the same places.
        let ascii = "\tfn main() {\tlet x = 1;\t// a trailing comment long enough to wrap";
        let mixed = ascii.replace('x', "é");
        for width in 1..40 {
            let a: Vec<usize> = wrapped(ascii, width)
                .iter()
                .map(|r| r.chars().count())
                .collect();
            let m: Vec<usize> = wrapped(&mixed, width)
                .iter()
                .map(|r| r.chars().count())
                .collect();
            assert_eq!(a, m, "width {width}");
        }
    }

    #[test]
    fn ascii_and_grapheme_paths_agree() {
        // The same words, once pure ASCII and once with a non-ASCII letter of
        // the same width, must wrap at the same places.
        let ascii = "the quick brown fox jumps over the lazy dog and keeps running";
        let mixed = ascii.replace('o', "ö");
        for width in 1..30 {
            let a: Vec<usize> = wrapped(ascii, width)
                .iter()
                .map(|r| r.chars().count())
                .collect();
            let m: Vec<usize> = wrapped(&mixed, width)
                .iter()
                .map(|r| r.chars().count())
                .collect();
            assert_eq!(a, m, "width {width}");
        }
    }

    #[test]
    fn rows_cover_the_text_and_never_exceed_the_width() {
        let text =
            "alpha  beta\tgamma\n\n日本語 mixed with ascii and a verylongwordthatmustbreak\n";
        for width in 1..24 {
            let rows = wrap(text, width);
            let mut expected_start = 0;
            for (i, row) in rows.iter().enumerate() {
                assert!(row.start <= row.end, "width {width} row {i}: {row:?}");
                assert_eq!(
                    row.start, expected_start,
                    "width {width} row {i} leaves a gap or overlaps"
                );
                // Each row is followed by the one byte the wrap consumed (a
                // space or a newline), or by nothing at a hard wrap.
                expected_start = match rows.get(i + 1) {
                    Some(next) if next.start == row.end => row.end,
                    _ => row.end + 1,
                };
                let raw = &text[row.start..row.end];
                let cells = display(raw).width();
                // A single grapheme wider than the row is taken anyway.
                let forced = raw.graphemes(true).count() == 1;
                assert!(
                    cells <= width || forced,
                    "width {width} row {i} is {cells} cells: {raw:?}"
                );
            }
            assert_eq!(rows.last().unwrap().end, text.len());
        }
    }

    // -- cursor movement ----------------------------------------------------

    #[test]
    fn move_up_and_down_keep_the_column() {
        // Column 2 of "def" goes to column 2 of "abc" and of "ghi".
        assert_eq!(moved("abc\ndef\nghi", 6, -1, 80), Some(2));
        assert_eq!(moved("abc\ndef\nghi", 2, 1, 80), Some(6));
        // Up from column 2 of the second line lands inside the indentation.
        assert_eq!(moved("    indented\nabcdef", 15, -1, 80), Some(2));
    }

    #[test]
    fn move_clamps_to_a_shorter_row() {
        assert_eq!(moved("longline\nab", 5, 1, 80), Some(11));
    }

    #[test]
    fn move_off_the_first_or_last_row_is_none() {
        assert_eq!(moved("only line", 4, -1, 80), None);
        assert_eq!(moved("only line", 4, 1, 80), None);
        assert_eq!(moved("abc\ndef", 1, -1, 80), None);
        assert_eq!(moved("abc\ndef", 5, 1, 80), None);
    }

    #[test]
    fn move_across_soft_wraps_keeps_the_column() {
        assert_eq!(moved("abcdefghijk", 8, -1, 4), Some(4));
        assert_eq!(moved("abcdefghijk", 2, 1, 4), Some(6));
        // An offset at a wrap point is on the row that follows.
        assert_eq!(moved("abcdefghijk", 4, -1, 4), Some(0));
        assert_eq!(moved("abcdefghijk", 4, 1, 4), Some(8));
    }

    #[test]
    fn move_across_word_wraps_uses_the_wrapped_rows() {
        let text = "jumping from the g in that jumping to the period after mates.";
        let period = text.rfind('.').unwrap();
        // Column 5 of "mates." is column 5 of "the period after".
        assert_eq!(moved(text, period, -1, 20), Some(43));
    }

    #[test]
    fn move_onto_a_shorter_wrapped_row_stays_on_that_row() {
        // Rows: "abcd" / "efgh" / "ijkl". From the end of the buffer (column
        // 4) the row above has no column 4, and its end is the start of the
        // row below: the cursor must land on its last character, not bounce
        // back to where the next row starts.
        assert_eq!(moved("abcdefghijkl", 12, -1, 4), Some(7));
        // After a word wrap the row's end is the dropped space, which still
        // shows on that row.
        let text = "jumping from the g in that jumping to the period after mates.";
        let end_of_second_row = text.find(" the period").unwrap();
        assert_eq!(
            moved(text, end_of_second_row, -1, 20),
            Some("jumping from the g".len())
        );
    }

    #[test]
    fn move_measures_wide_characters_in_cells() {
        // Column 2 of the ASCII row is the second CJK character, not the
        // third byte.
        let text = "日本語\nabcd";
        let from = text.find('c').unwrap();
        assert_eq!(moved(text, from, -1, 80), Some("日".len()));
    }

    #[test]
    fn move_by_zero_and_out_of_range_cursor_are_safe() {
        assert_eq!(moved("abc", 2, 0, 80), Some(2));
        assert_eq!(moved("abc\ndef", 999, -1, 80), Some(3));
        // A cursor inside a multi-byte character is pulled back to its start.
        assert_eq!(moved("é", 1, 0, 80), Some(0));
    }

    // -- view ---------------------------------------------------------------

    #[test]
    fn view_shows_every_row_when_they_fit() {
        let v = view_of("one\ntwo\nthree", 13, 40, 5);
        assert_eq!(v.rows, vec!["one", "two", "three"]);
        assert_eq!((v.first, v.total, v.lines), (0, 3, 3));
        assert_eq!((v.cursor_row, v.cursor_line, v.cursor_col), (2, 2, 5));
        assert_eq!(
            (v.before.as_str(), v.at.as_str(), v.after.as_str()),
            ("three", " ", "")
        );
    }

    #[test]
    fn view_window_follows_the_cursor() {
        let text = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        // Cursor at the end: the window is the last rows.
        let end = view_of(&text, text.len(), 40, 5);
        assert_eq!(end.rows.len(), 5);
        assert_eq!(end.rows.last().unwrap(), "line 99");
        assert_eq!((end.first, end.total, end.cursor_row), (95, 100, 99));

        // Cursor at the start: the window is the first rows.
        let start = view_of(&text, 0, 40, 5);
        assert_eq!(start.rows.first().unwrap(), "line 0");
        assert_eq!((start.first, start.cursor_row), (0, 0));

        // Cursor in the middle: its row is the middle of the window.
        let cursor = text.find("line 50").unwrap();
        let mid = view_of(&text, cursor, 40, 5);
        assert_eq!(mid.first, 48);
        assert_eq!(mid.rows[2], "line 50");
        assert_eq!((mid.cursor_row, mid.cursor_line), (50, 50));
    }

    #[test]
    fn view_splits_the_cursor_row_around_the_cursor_cell() {
        let v = view_of("hello", 1, 40, 3);
        assert_eq!(
            (v.before.as_str(), v.at.as_str(), v.after.as_str()),
            ("h", "e", "llo")
        );
        assert_eq!(v.cursor_col, 1);
    }

    #[test]
    fn view_cursor_cell_holds_a_whole_multibyte_character() {
        // The cursor is on "é" (two bytes). Slicing one byte, as the Lua
        // panel used to, produced invalid UTF-8 and blanked the rest of the
        // row.
        let v = view_of("héllo", 1, 40, 3);
        assert_eq!(
            (v.before.as_str(), v.at.as_str(), v.after.as_str()),
            ("h", "é", "llo")
        );
        // Wide characters before the cursor count two cells each.
        let v = view_of("日本x", "日本".len(), 40, 3);
        assert_eq!((v.at.as_str(), v.cursor_col), ("x", 4));
        // A cursor inside a cluster shows the whole cluster.
        let v = view_of("ae\u{301}b", 2, 40, 3);
        assert_eq!(
            (v.before.as_str(), v.at.as_str(), v.after.as_str()),
            ("a", "e\u{301}", "b")
        );
        assert_eq!(v.cursor_col, 1);
    }

    #[test]
    fn view_cursor_on_a_tab_takes_its_first_cell() {
        let v = view_of("a\tb", 1, 40, 3);
        assert_eq!(
            (v.before.as_str(), v.at.as_str(), v.after.as_str()),
            ("a", " ", "  b")
        );
        assert_eq!(v.cursor_col, 1);
        // After the tab the cursor is at the tab stop.
        assert_eq!(view_of("a\tb", 2, 40, 3).cursor_col, 4);
    }

    #[test]
    fn view_cursor_at_a_wrap_point_is_on_the_following_row() {
        // Offset 4 starts the second row of "abcd" / "efgh".
        let v = view_of("abcdefgh", 4, 4, 5);
        assert_eq!((v.cursor_row, v.cursor_col), (1, 0));
        assert_eq!(v.at, "e");
        // On the space a word wrap dropped, the cursor trails its row.
        let v = view_of("abcd efgh", 4, 4, 5);
        assert_eq!((v.cursor_row, v.cursor_col), (0, 4));
        assert_eq!((v.before.as_str(), v.at.as_str()), ("abcd", " "));
    }

    #[test]
    fn view_never_shows_control_characters() {
        // ESC and BEL would be acted on by the terminal if drawn.
        let v = view_of("a\u{1b}[31mb\u{7}c", 0, 40, 3);
        assert_eq!(v.rows, vec!["a[31mbc"]);
        assert_eq!(format!("{}{}{}", v.before, v.at, v.after), "a[31mbc");
        // The cursor on a control character still gets a cell.
        let v = view_of("a\u{7}b", 1, 40, 3);
        assert_eq!(
            (v.before.as_str(), v.at.as_str(), v.after.as_str()),
            ("a", " ", "b")
        );
    }

    #[test]
    fn view_counts_lines_and_rows_separately() {
        let v = view_of("abcdefgh\nxy", 9, 4, 10);
        assert_eq!((v.total, v.lines), (3, 2));
        assert_eq!((v.cursor_row, v.cursor_line), (2, 1));
    }

    #[test]
    fn view_clamps_a_cursor_past_the_end_or_inside_a_character() {
        let v = view_of("abc", 99, 40, 3);
        assert_eq!(v.cursor_col, 3);
        let v = view_of("é", 1, 40, 3);
        assert_eq!((v.at.as_str(), v.cursor_col), ("é", 0));
    }

    // -- cache --------------------------------------------------------------

    #[test]
    fn cache_reuses_rows_until_the_text_or_width_changes() {
        let mut cache = WrapCache::default();
        let first = cache.rows("abcdefgh", 4).to_vec();
        assert_eq!(first.len(), 2);
        // Same input: the same rows come back.
        assert_eq!(cache.rows("abcdefgh", 4), first.as_slice());
        // A different width or text is wrapped again.
        assert_eq!(cache.rows("abcdefgh", 8).len(), 1);
        assert_eq!(cache.rows("abcdefghijkl", 8).len(), 2);
        // An empty buffer is a valid, cacheable input.
        assert_eq!(cache.rows("", 8).len(), 1);
        assert_eq!(cache.rows("", 8).len(), 1);
    }
}
