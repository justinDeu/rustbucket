//! Terminal text measuring and wrapping for the UI Lua stdlib.
//!
//! One definition of "how wide is this text" for everything that lays out
//! transcript rows: grapheme clusters measured with `unicode-width`, the same
//! way ratatui measures them when it paints. The Lua stdlib used to carry its
//! own range tables, which disagreed with the painter on emoji and combining
//! marks.

use std::hash::{Hash, Hasher};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Tab stop used when expanding `\t` into spaces.
const TAB_STOP: usize = 4;

/// Display width of `s` in terminal cells. Control characters count as zero.
pub fn width(s: &str) -> usize {
    if s.is_ascii() {
        return s.bytes().filter(|b| (0x20..0x7f).contains(b)).count();
    }
    s.graphemes(true).map(grapheme_width).sum()
}

/// Cut `s` to `max` terminal columns, ending with `…` when something was
/// cut. Columns are counted a grapheme cluster at a time, as the painter
/// counts them, and a cut never splits a cluster.
pub fn ellipsize(s: &str, max: usize) -> String {
    if painted_width(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    // One column is kept for the ellipsis.
    let mut used = 1;
    for g in s.graphemes(true) {
        let w = painted_grapheme_width(g);
        if used + w > max {
            break;
        }
        out.push_str(g);
        used += w;
    }
    out.push('\u{2026}');
    out
}

/// `s` cut to `max` terminal columns from the left, so the end of a path
/// stays. A cut starts with `…`. Measures and cuts as [`ellipsize`] does.
pub fn ellipsize_start(s: &str, max: usize) -> String {
    if painted_width(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 1;
    for g in s.graphemes(true).rev() {
        let w = painted_grapheme_width(g);
        if used + w > max {
            break;
        }
        kept.push(g);
        used += w;
    }
    kept.reverse();
    format!("\u{2026}{}", kept.concat())
}

/// Columns `s` takes when a widget paints it as it is. Unlike [`width`], a
/// control character counts one column: wrapping drops it, but a widget that
/// paints the text unwrapped gives it a cell, which the frame scrub blanks.
/// A cut sized this way fits whether or not the caller flattened the text.
fn painted_width(s: &str) -> usize {
    // A line break of two bytes is one cluster, so it takes the slow path.
    if s.is_ascii() && !s.contains("\r\n") {
        return s.len();
    }
    s.graphemes(true).map(painted_grapheme_width).sum()
}

fn painted_grapheme_width(g: &str) -> usize {
    if is_control(g) {
        return 1;
    }
    UnicodeWidthStr::width(g)
}

fn grapheme_width(g: &str) -> usize {
    if is_control(g) {
        return 0;
    }
    UnicodeWidthStr::width(g)
}

fn is_control(g: &str) -> bool {
    g.chars().next().is_some_and(char::is_control)
}

/// Stable 64-bit hash of `bytes`, folded into a Lua-sized signed integer.
/// Not a security boundary: cache keys only.
pub fn hash(bytes: &[u8]) -> i64 {
    let mut hasher = std::hash::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish() as i64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapMode {
    /// Break at spaces. A token wider than a row is broken inside. Leading
    /// spaces survive, spaces at a break are dropped.
    Word,
    /// Break only where a row is full. Every space stays. Code uses this.
    Char,
}

/// A run of text wrapped as a unit. `tag` is an opaque id the caller maps back
/// to a style, so the wrapper never touches style strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seg {
    pub text: String,
    pub tag: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Space,
    Newline,
    Word,
    /// A grapheme that may be followed by a break with no space, as in CJK
    /// text. Wrapping may split before and after it.
    Ideograph,
}

struct Cell<'a> {
    text: std::borrow::Cow<'a, str>,
    width: usize,
    tag: usize,
    kind: Kind,
}

/// CJK ideographs, kana, hangul and fullwidth forms. Text in these scripts has
/// no spaces, so a break is allowed between any two of them.
fn is_ideograph(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA960..=0xA97F
        | 0xAC00..=0xD7FF
        | 0xF900..=0xFAFF
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x20000..=0x3FFFF)
}

fn cells<'a>(spans: &[(&'a str, usize)]) -> Vec<Cell<'a>> {
    let mut out = Vec::new();
    let mut col = 0usize;
    for &(text, tag) in spans {
        for g in text.graphemes(true) {
            match g {
                "\n" | "\r\n" | "\r" => {
                    out.push(Cell {
                        text: "".into(),
                        width: 0,
                        tag,
                        kind: Kind::Newline,
                    });
                    col = 0;
                }
                "\t" => {
                    let n = TAB_STOP - (col % TAB_STOP);
                    for _ in 0..n {
                        out.push(Cell {
                            text: " ".into(),
                            width: 1,
                            tag,
                            kind: Kind::Space,
                        });
                    }
                    col += n;
                }
                " " => {
                    out.push(Cell {
                        text: " ".into(),
                        width: 1,
                        tag,
                        kind: Kind::Space,
                    });
                    col += 1;
                }
                // Escape sequences in model or tool text must never reach the
                // terminal, so control characters are dropped here.
                g if is_control(g) => {}
                g => {
                    let w = UnicodeWidthStr::width(g);
                    let kind = if g.chars().next().is_some_and(is_ideograph) {
                        Kind::Ideograph
                    } else {
                        Kind::Word
                    };
                    out.push(Cell {
                        text: g.into(),
                        width: w,
                        tag,
                        kind,
                    });
                    col += w;
                }
            }
        }
    }
    out
}

/// End (exclusive) of the unbreakable segment that starts at `i`.
fn segment_end(cells: &[Cell], i: usize) -> usize {
    let mut j = i;
    while j < cells.len() {
        let kind = cells[j].kind;
        if kind == Kind::Space || kind == Kind::Newline {
            break;
        }
        j += 1;
        if kind == Kind::Ideograph {
            break;
        }
        if j < cells.len() && cells[j].kind == Kind::Ideograph {
            break;
        }
    }
    j
}

fn seg_width(cells: &[Cell], from: usize, to: usize) -> usize {
    cells[from..to].iter().map(|c| c.width).sum()
}

/// Rows under construction.
struct Rows<'c, 'a> {
    done: Vec<Vec<&'c Cell<'a>>>,
    cur: Vec<&'c Cell<'a>>,
    width: usize,
    has_word: bool,
    /// Cells of indentation a row that continues a line starts with.
    hang: usize,
    /// One space, for the indentation. Its tag is the first span's.
    indent: &'c Cell<'a>,
    /// Cells of indentation the current row starts with.
    base: usize,
}

impl<'c, 'a> Rows<'c, 'a> {
    /// End the row because its logical line ended.
    fn emit(&mut self) {
        self.done.push(std::mem::take(&mut self.cur));
        self.width = 0;
        self.base = 0;
        self.has_word = false;
    }

    /// End the row because the line goes on: the next one is indented.
    fn wrap(&mut self) {
        self.emit();
        for _ in 0..self.hang {
            self.cur.push(self.indent);
        }
        self.width = self.hang;
        self.base = self.hang;
    }

    /// Nothing but indentation is on the row.
    fn is_fresh(&self) -> bool {
        self.width == self.base
    }

    fn push(&mut self, cell: &'c Cell<'a>) {
        self.width += cell.width;
        self.cur.push(cell);
    }

    fn push_all(&mut self, cells: &'c [Cell<'a>]) {
        for cell in cells {
            self.push(cell);
        }
    }
}

/// Wrap styled text into rows at most `max_width` cells wide (a single
/// grapheme wider than the row still gets a row of its own).
pub fn wrap(spans: &[(&str, usize)], max_width: usize, mode: WrapMode) -> Vec<Vec<Seg>> {
    wrap_measured(spans, max_width, mode)
        .into_iter()
        .map(|(row, _)| row)
        .collect()
}

/// [`wrap`] with each row's display width, which callers need to pad or align
/// the row.
pub fn wrap_measured(
    spans: &[(&str, usize)],
    max_width: usize,
    mode: WrapMode,
) -> Vec<(Vec<Seg>, usize)> {
    wrap_hanging(spans, max_width, mode, 0)
}

/// [`wrap_measured`] where a row that continues a line starts `hang` cells in,
/// so wrapped output stays under the text it belongs to. A `hang` of half the
/// row or more is ignored: there would be no room left to write in.
pub fn wrap_hanging(
    spans: &[(&str, usize)],
    max_width: usize,
    mode: WrapMode,
    hang: usize,
) -> Vec<(Vec<Seg>, usize)> {
    let max = max_width.max(1);
    let cells = cells(spans);
    let indent = Cell {
        text: " ".into(),
        width: 1,
        tag: spans.first().map_or(0, |&(_, tag)| tag),
        kind: Kind::Space,
    };
    let mut rows = Rows {
        done: Vec::new(),
        cur: Vec::new(),
        width: 0,
        has_word: false,
        hang: if hang * 2 < max { hang } else { 0 },
        indent: &indent,
        base: 0,
    };

    let n = cells.len();
    let mut i = 0;
    match mode {
        WrapMode::Char => {
            for cell in &cells {
                if cell.kind == Kind::Newline {
                    rows.emit();
                    continue;
                }
                if !rows.is_fresh() && rows.width + cell.width > max {
                    rows.wrap();
                }
                rows.push(cell);
            }
        }
        WrapMode::Word => {
            while i < n {
                match cells[i].kind {
                    Kind::Newline => {
                        rows.emit();
                        i += 1;
                    }
                    Kind::Space => {
                        let start = i;
                        while i < n && cells[i].kind == Kind::Space {
                            i += 1;
                        }
                        let ws_w = seg_width(&cells, start, i);
                        if rows.width == 0 {
                            // Leading indentation is kept.
                            rows.push_all(&cells[start..i]);
                        } else if rows.is_fresh() {
                            // A gap at a break is dropped.
                        } else {
                            // Keep the gap only if the next segment still fits.
                            let next_w = seg_width(&cells, i, segment_end(&cells, i));
                            if rows.width + ws_w + next_w <= max {
                                rows.push_all(&cells[start..i]);
                            } else {
                                rows.wrap();
                            }
                        }
                    }
                    Kind::Word | Kind::Ideograph => {
                        let end = segment_end(&cells, i);
                        let w = seg_width(&cells, i, end);
                        if w <= max {
                            if rows.has_word && rows.width + w > max {
                                rows.wrap();
                            }
                            rows.push_all(&cells[i..end]);
                            rows.has_word = true;
                        } else {
                            // Wider than a row: spill grapheme by grapheme.
                            for cell in &cells[i..end] {
                                if rows.has_word && rows.width + cell.width > max {
                                    rows.wrap();
                                }
                                rows.push(cell);
                                rows.has_word = true;
                            }
                        }
                        i = end;
                    }
                }
            }
        }
    }
    // A break with nothing after it leaves a row of indentation only.
    if rows.base > 0 && rows.is_fresh() {
        rows.cur.clear();
    }
    if !rows.cur.is_empty() {
        rows.emit();
    }
    let mut done = rows.done;
    if done.is_empty() {
        done.push(Vec::new());
    }

    done.into_iter()
        .map(|row| {
            let width = row.iter().map(|c| c.width).sum();
            let mut segs: Vec<Seg> = Vec::new();
            for cell in row {
                match segs.last_mut() {
                    Some(last) if last.tag == cell.tag => last.text.push_str(&cell.text),
                    _ => segs.push(Seg {
                        text: cell.text.to_string(),
                        tag: cell.tag,
                    }),
                }
            }
            (segs, width)
        })
        .collect()
}

/// Rows of a plain string, one `String` per row. Convenience over [`wrap`].
pub fn wrap_plain(text: &str, max_width: usize, mode: WrapMode) -> Vec<String> {
    wrap(&[(text, 0)], max_width, mode)
        .into_iter()
        .map(|row| row.into_iter().map(|s| s.text).collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str, w: usize) -> Vec<String> {
        wrap_plain(text, w, WrapMode::Word)
    }

    fn hung(text: &str, w: usize, hang: usize, mode: WrapMode) -> Vec<String> {
        wrap_hanging(&[(text, 0)], w, mode, hang)
            .into_iter()
            .map(|(row, _)| row.into_iter().map(|s| s.text).collect())
            .collect()
    }

    #[test]
    fn a_wrapped_row_hangs_under_the_text_it_continues() {
        assert_eq!(
            hung(
                "log: /tmp/a/long/path/that/does/not/fit",
                16,
                4,
                WrapMode::Word
            ),
            [
                "log:",
                "    /tmp/a/long/",
                "    path/that/do",
                "    es/not/fit"
            ]
        );
        assert_eq!(
            hung("one two three four five six", 14, 2, WrapMode::Word),
            ["one two three", "  four five", "  six"]
        );
    }

    #[test]
    fn a_new_line_starts_flush_and_a_break_gap_is_not_kept() {
        assert_eq!(
            hung("aaaa bbbb\ncccc dddd", 9, 2, WrapMode::Word),
            ["aaaa bbbb", "cccc dddd"]
        );
        assert_eq!(
            hung("aaaa bbbb cccc", 9, 2, WrapMode::Word),
            ["aaaa bbbb", "  cccc"]
        );
        // A trailing space that no longer fits makes no empty row.
        assert_eq!(hung("aaaa bbbb ", 9, 2, WrapMode::Word), ["aaaa bbbb"]);
    }

    #[test]
    fn a_hang_of_half_the_row_or_more_is_ignored() {
        assert_eq!(
            hung("aaaa bbbb cccc", 8, 4, WrapMode::Word),
            rows("aaaa bbbb cccc", 8)
        );
        assert_eq!(hung("x y z", 6, 0, WrapMode::Word), rows("x y z", 6));
    }

    #[test]
    fn char_mode_hangs_too() {
        assert_eq!(
            hung("abcdefghij", 6, 2, WrapMode::Char),
            ["abcdef", "  ghij"]
        );
    }

    /// Every cut of `s`, from either end, fits the columns it was given.
    fn assert_cuts_fit(s: &str) {
        for max in 0..=width(s) + 1 {
            for cut in [ellipsize(s, max), ellipsize_start(s, max)] {
                assert!(width(&cut) <= max, "{cut:?} is wider than {max}");
                // ratatui measures a whole string the same way.
                assert!(
                    UnicodeWidthStr::width(cut.as_str()) <= max,
                    "{cut:?} paints wider than {max}"
                );
            }
        }
    }

    #[test]
    fn ellipsize_leaves_text_that_fits_alone() {
        assert_eq!(ellipsize("abc", 3), "abc");
        assert_eq!(ellipsize_start("abc", 3), "abc");
        assert_eq!(ellipsize("", 0), "");
        assert_eq!(ellipsize("abc", 0), "");
        assert_eq!(ellipsize_start("abc", 0), "");
    }

    #[test]
    fn ellipsize_keeps_one_column_for_the_ellipsis() {
        assert_eq!(ellipsize("abcdef", 4), "abc\u{2026}");
        assert_eq!(ellipsize_start("abcdef", 4), "\u{2026}def");
        assert_eq!(ellipsize("abcdef", 1), "\u{2026}");
        assert_eq!(ellipsize_start("abcdef", 1), "\u{2026}");
    }

    #[test]
    fn ellipsize_never_takes_half_of_a_wide_character() {
        let s = "\u{65e5}\u{672c}\u{8a9e}\u{65e5}\u{672c}\u{8a9e}";
        assert_eq!(ellipsize(s, 6), "\u{65e5}\u{672c}\u{2026}");
        assert_eq!(ellipsize(s, 5), "\u{65e5}\u{672c}\u{2026}");
        assert_eq!(ellipsize_start(s, 5), "\u{2026}\u{672c}\u{8a9e}");
        assert_cuts_fit(s);
    }

    #[test]
    fn ellipsize_counts_terminal_columns() {
        assert_eq!(ellipsize("short", 10), "short");
        assert_eq!(ellipsize("exactly ten", 11), "exactly ten");
        assert_eq!(ellipsize("a longer title than fits", 10), "a longer …");
        assert_eq!(ellipsize("anything", 0), "");
        // Each of these takes two columns.
        assert_eq!(ellipsize("日本語のタイトル", 7), "日本語…");
        assert_eq!(ellipsize("日本語", 6), "日本語");
    }

    /// Regression: widths were summed per character, so a heart with its
    /// emoji selector counted one column and painted two.
    #[test]
    fn ellipsize_counts_an_emoji_sequence_as_the_columns_it_paints() {
        let heart = "\u{2764}\u{fe0f}";
        let s = heart.repeat(6);
        assert_eq!(width(&s), 12);
        assert_eq!(ellipsize(&s, 6), format!("{}\u{2026}", heart.repeat(2)));
        assert_eq!(
            ellipsize_start(&s, 6),
            format!("\u{2026}{}", heart.repeat(2))
        );
        assert_cuts_fit(&s);
        // A family joined by zero-width joiners is one cluster: whole or absent.
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let s = format!("ab{family}cd");
        assert_cuts_fit(&s);
        for max in 0..=width(&s) {
            let cut = ellipsize(&s, max);
            assert!(
                cut.contains(family) || !cut.contains('\u{200d}'),
                "{cut:?} splits the family"
            );
        }
    }

    #[test]
    fn ellipsize_keeps_a_combining_mark_with_its_base() {
        let s = "e\u{301}e\u{301}e\u{301}e\u{301}";
        assert_eq!(width(s), 4);
        assert_eq!(ellipsize(s, 3), "e\u{301}e\u{301}\u{2026}");
        assert_eq!(ellipsize_start(s, 3), "\u{2026}e\u{301}e\u{301}");
    }

    /// A control character that reaches a cell takes it, so a cut leaves room
    /// for one. Callers that measure with `width` flatten the text first.
    #[test]
    fn ellipsize_gives_a_control_character_the_cell_it_is_painted_in() {
        assert_eq!(width("Run\tit"), 5);
        assert_eq!(ellipsize("Run\tit", 6), "Run\tit");
        assert_eq!(ellipsize("Run\tit", 5), "Run\t\u{2026}");
        assert_eq!(ellipsize_start("Run\tit", 5), "\u{2026}n\tit");
        assert_cuts_fit("one\r\ntwo\u{1b}[0m");
        // A two byte line break is one cluster and one cell, with or without
        // other text that is not ASCII around it.
        assert_eq!(ellipsize("a\r\nb", 3), "a\r\nb");
        assert_eq!(ellipsize("\u{e9}\r\nb", 3), "\u{e9}\r\nb");
        assert_eq!(ellipsize("a\r\nbc", 3), "a\r\n\u{2026}");
        assert_eq!(ellipsize("\u{e9}\r\nbc", 3), "\u{e9}\r\n\u{2026}");
    }

    #[test]
    fn width_counts_cells_not_chars() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("日本語"), 6);
        assert_eq!(width("e\u{301}"), 1, "combining mark adds nothing");
        assert_eq!(width("👍"), 2);
        assert_eq!(
            width("👨\u{200d}👩\u{200d}👧"),
            2,
            "ZWJ family is one glyph"
        );
        assert_eq!(width("a\u{1b}[31mb"), 6, "ESC is dropped, the rest is text");
    }

    #[test]
    fn word_wrap_breaks_at_spaces() {
        assert_eq!(
            rows("hello brave new world", 11),
            ["hello brave", "new world"]
        );
        assert_eq!(rows("a b", 1), ["a", "b"]);
    }

    #[test]
    fn leading_indent_survives_and_break_spaces_drop() {
        assert_eq!(rows("    indented text", 20), ["    indented text"]);
        assert_eq!(rows("aaa bbb", 3), ["aaa", "bbb"]);
    }

    #[test]
    fn long_token_is_broken_inside() {
        assert_eq!(rows("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(rows("ab abcdefgh", 4), ["ab", "abcd", "efgh"]);
    }

    #[test]
    fn newlines_are_hard_breaks_and_blank_lines_stay() {
        assert_eq!(rows("a\n\nb", 10), ["a", "", "b"]);
        assert_eq!(rows("a\n", 10), ["a"]);
        assert_eq!(rows("", 10), [""]);
    }

    #[test]
    fn tabs_expand_against_the_running_column() {
        assert_eq!(rows("a\tb", 20), ["a   b"]);
        assert_eq!(rows("ab\tc", 20), ["ab  c"]);
    }

    #[test]
    fn cjk_wraps_by_cell_width_and_never_splits_a_glyph() {
        let wrapped = rows("日本語のテキスト", 6);
        assert_eq!(wrapped, ["日本語", "のテキ", "スト"]);
        for row in &wrapped {
            assert!(width(row) <= 6);
        }
    }

    #[test]
    fn cjk_after_latin_breaks_between_glyphs() {
        let wrapped = rows("see 日本語です now", 9);
        for row in &wrapped {
            assert!(width(row) <= 9, "{row:?}");
        }
        assert_eq!(
            wrapped.concat().replace(' ', ""),
            "see日本語です now".replace(' ', "")
        );
    }

    #[test]
    fn wide_glyph_wider_than_the_row_still_lands() {
        assert_eq!(rows("日", 1), ["日"]);
    }

    #[test]
    fn emoji_sequences_stay_whole() {
        let family = "👨\u{200d}👩\u{200d}👧";
        let wrapped = rows(&format!("{family}{family}{family}"), 2);
        assert_eq!(wrapped.len(), 3);
        assert!(wrapped.iter().all(|r| r == family));
    }

    #[test]
    fn char_mode_keeps_every_space() {
        assert_eq!(wrap_plain("a  b   c", 4, WrapMode::Char), ["a  b", "   c"]);
    }

    #[test]
    fn measured_rows_report_their_width() {
        let rows = wrap_measured(&[("日本 ab", 0)], 20, WrapMode::Word);
        assert_eq!(rows[0].1, 7);
        let rows = wrap_measured(&[("", 0)], 20, WrapMode::Word);
        assert_eq!(rows[0].1, 0);
    }

    #[test]
    fn style_tags_survive_wrapping() {
        let out = wrap(&[("foo ", 1), ("bar", 2), (" baz", 1)], 7, WrapMode::Word);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0],
            [
                Seg {
                    text: "foo ".into(),
                    tag: 1
                },
                Seg {
                    text: "bar".into(),
                    tag: 2
                }
            ]
        );
        assert_eq!(
            out[1],
            [Seg {
                text: "baz".into(),
                tag: 1
            }]
        );
    }

    #[test]
    fn control_characters_never_reach_the_output() {
        let out = wrap_plain("a\u{1b}[2Jb\u{7}", 20, WrapMode::Word);
        assert_eq!(out, ["a[2Jb"]);
    }

    #[test]
    fn hash_is_stable_and_content_sensitive() {
        assert_eq!(hash(b"abc"), hash(b"abc"));
        assert_ne!(hash(b"abc"), hash(b"abd"));
    }
}
