//! `rb.text` (`lua-api.md` 1.8): measuring, cutting, wrapping and diffing
//! text the way the terminal shows it.

use super::fail;
use mlua::{Lua, Table};
use rb_lua::doc::{FnDoc, bind};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const DEFAULT_ELLIPSIS: &str = "\u{2026}";
const DEFAULT_CONTEXT: usize = 3;
const DEFAULT_MAX_LINES: usize = 200;

/// The longest prefix of `text`, on a grapheme boundary, that fits `width`
/// cells.
fn prefix_within(text: &str, width: usize) -> &str {
    let mut used = 0;
    let mut end = 0;
    for (at, grapheme) in text.grapheme_indices(true) {
        let next = used + grapheme.width();
        if next > width {
            break;
        }
        used = next;
        end = at + grapheme.len();
    }
    &text[..end]
}

/// `text` cut to `width` cells, with `ellipsis` where it was cut. Text that
/// fits is returned as it is. An ellipsis wider than the room is left out.
pub fn truncate(text: &str, width: usize, ellipsis: &str) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let room = width.saturating_sub(ellipsis.width());
    if ellipsis.width() > width {
        return prefix_within(text, width).to_string();
    }
    format!("{}{ellipsis}", prefix_within(text, room))
}

/// Break `word` into pieces of at most `width` cells.
fn break_word(word: &str, width: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut rest = word;
    while !rest.is_empty() {
        let mut piece = prefix_within(rest, width);
        if piece.is_empty() {
            // One grapheme wider than the line: it gets a line of its own.
            piece = rest.graphemes(true).next().unwrap_or(rest);
        }
        pieces.push(piece.to_string());
        rest = &rest[piece.len()..];
    }
    pieces
}

/// Wrap `text` into lines of at most `width` cells. Lines break at spaces,
/// runs of white space inside a line become one space, a word wider than the
/// width breaks on a grapheme boundary, and a line break of the text stays.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut current = String::new();
        let mut used = 0;
        for word in line.split_whitespace() {
            for piece in break_word(word, width) {
                let cells = piece.width();
                if used == 0 {
                    current = piece;
                    used = cells;
                } else if used + 1 + cells <= width {
                    current.push(' ');
                    current.push_str(&piece);
                    used += 1 + cells;
                } else {
                    out.push(std::mem::take(&mut current));
                    current = piece;
                    used = cells;
                }
            }
        }
        out.push(current);
    }
    out
}

pub fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

struct DiffOptions {
    context: usize,
    max_lines: usize,
    a_name: String,
    b_name: String,
}

fn diff_options(opts: Option<Table>) -> mlua::Result<DiffOptions> {
    let what = "rb.text.diff";
    let mut found = DiffOptions {
        context: DEFAULT_CONTEXT,
        max_lines: DEFAULT_MAX_LINES,
        a_name: "a".to_string(),
        b_name: "b".to_string(),
    };
    for (key, value) in super::options(what, opts, &["context", "max_lines", "a_name", "b_name"])? {
        let count = |value: &mlua::Value| match value {
            mlua::Value::Integer(n) if *n >= 0 => Ok(*n as usize),
            _ => Err(fail(
                what,
                format!("option {key} must be a non-negative integer"),
            )),
        };
        let name = |value: &mlua::Value| match value {
            mlua::Value::String(text) => Ok(text.to_str()?.to_string()),
            _ => Err(fail(what, format!("option {key} must be a string"))),
        };
        match key.as_str() {
            "context" => found.context = count(&value)?,
            "max_lines" => found.max_lines = count(&value)?,
            "a_name" => found.a_name = name(&value)?,
            _ => found.b_name = name(&value)?,
        }
    }
    Ok(found)
}

/// A unified diff of `a` into `b`, cut at `max_lines` lines. Empty when the
/// texts are equal.
fn diff(a: &str, b: &str, options: &DiffOptions) -> String {
    let mut config = similar::TextDiff::configure();
    // A diff of two huge texts is not worth the VM's thread: past this the
    // result is a correct diff that is not the shortest.
    config.timeout(std::time::Duration::from_millis(1000));
    let text = config
        .diff_lines(a, b)
        .unified_diff()
        .context_radius(options.context)
        .header(&options.a_name, &options.b_name)
        .to_string();
    if text.is_empty() {
        return text;
    }
    let all: Vec<&str> = text.lines().collect();
    if all.len() <= options.max_lines {
        return text;
    }
    let mut cut = all[..options.max_lines].join("\n");
    cut.push_str(&format!(
        "\n... {} more lines",
        all.len() - options.max_lines
    ));
    cut.push('\n');
    cut
}

pub fn install(lua: &Lua) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "text")?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.text.width",
            "fun(s: string): integer",
            "The width of the text in terminal cells.",
        ),
        |_, text: String| Ok(text.width()),
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.text.truncate",
            "fun(s: string, width: integer, ellipsis: string?): string",
            "Cut the text to `width` cells on a grapheme boundary, ending in `ellipsis` (default `…`) when something was cut.",
        ),
        |_, (text, width, ellipsis): (String, i64, Option<String>)| {
            let width = usize::try_from(width)
                .map_err(|_| fail("rb.text.truncate", "width must not be negative"))?;
            Ok(truncate(
                &text,
                width,
                ellipsis.as_deref().unwrap_or(DEFAULT_ELLIPSIS),
            ))
        },
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.text.wrap",
            "fun(s: string, width: integer): string[]",
            "Wrap the text into lines of at most `width` cells. Breaks fall at spaces and at the text's own line breaks. A word wider than the width is broken.",
        ),
        |_, (text, width): (String, i64)| {
            let width = usize::try_from(width)
                .ok()
                .filter(|width| *width > 0)
                .ok_or_else(|| fail("rb.text.wrap", "width must be at least 1"))?;
            Ok(wrap(&text, width))
        },
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.text.lines",
            "fun(s: string): string[]",
            "Split the text at line breaks. A final break makes no empty line at the end, and `\\r\\n` ends a line.",
        ),
        |_, text: String| Ok(lines(&text)),
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.text.diff",
            "fun(a: string, b: string, opts: { context: integer?, max_lines: integer?, a_name: string?, b_name: string? }?): string",
            "A unified diff of `a` into `b`. `context` lines around each change (3), at most `max_lines` lines (200) with a count of what was left out. Empty when the texts are equal.",
        ),
        |_, (a, b, opts): (String, String, Option<Table>)| Ok(diff(&a, &b, &diff_options(opts)?)),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_cuts_on_a_grapheme_and_counts_cells() {
        assert_eq!(truncate("hello", 10, "…"), "hello");
        assert_eq!(truncate("hello world", 8, "…"), "hello w…");
        // A wide character takes two cells and is never split.
        assert_eq!(truncate("日本語です", 5, "…"), "日本…");
        // A family emoji is one grapheme of many code points.
        assert_eq!(truncate("a👨‍👩‍👧b", 3, ""), "a👨‍👩‍👧");
        assert_eq!(truncate("hello", 0, "…"), "");
        assert_eq!(truncate("hello", 1, "..."), "h");
    }

    #[test]
    fn wrap_breaks_at_spaces_and_inside_long_words() {
        assert_eq!(wrap("aaa bbb ccc", 7), ["aaa bbb", "ccc"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("one\n\ntwo three", 20), ["one", "", "two three"]);
        assert_eq!(wrap("a   b", 10), ["a b"]);
        assert_eq!(wrap("", 5), Vec::<String>::new());
        assert_eq!(wrap("日本語", 4), ["日本", "語"]);
    }

    #[test]
    fn lines_drop_the_final_empty_line() {
        assert_eq!(lines("a\nb\n"), ["a", "b"]);
        assert_eq!(lines("a\r\nb"), ["a", "b"]);
        assert_eq!(lines(""), Vec::<String>::new());
        assert_eq!(lines("\n"), [""]);
    }

    #[test]
    fn diff_is_unified_empty_when_equal_and_cut_at_the_limit() {
        let options = DiffOptions {
            context: 1,
            max_lines: 200,
            a_name: "old".into(),
            b_name: "new".into(),
        };
        assert_eq!(diff("a\nb\n", "a\nb\n", &options), "");
        let text = diff("a\nb\nc\n", "a\nB\nc\n", &options);
        assert!(text.starts_with("--- old\n+++ new\n@@"), "{text}");
        assert!(text.contains("-b\n+B\n"), "{text}");
        let short = DiffOptions {
            max_lines: 3,
            ..options
        };
        let cut = diff("a\nb\nc\n", "a\nB\nc\n", &short);
        assert!(cut.contains("more lines"), "{cut}");
        assert_eq!(cut.lines().count(), 4);
    }
}
