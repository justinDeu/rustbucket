//! OSC 8 hyperlinks for the `link` render node.
//!
//! A terminal that understands `ESC ] 8 ; ; url BEL text ESC ] 8 ; ; BEL`
//! makes `text` a link. One that does not may print the sequence's own
//! characters, so the sequence goes out only where the terminal is known to
//! take it.
//!
//! ratatui measures a cell by the width of its symbol, and a cell whose symbol
//! is wider than one makes the diff skip the cell after it. The width it
//! reads counts the characters of the sequence too, so the link's first cell
//! carries the whole sequence and the whole text, and the cells after it are
//! marked skipped, so the terminal draws the text once, from the first.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use std::cell::Cell;
use std::sync::OnceLock;
use unicode_width::UnicodeWidthStr;

const OPEN: &str = "\x1b]8;;";
const BEL: char = '\x07';
const CLOSE: &str = "\x1b]8;;\x07";

thread_local! {
    /// A test's answer to [`supported`], so it does not depend on the
    /// environment of the machine that runs it.
    static OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Force [`supported`] on this thread. `None` goes back to detection.
#[cfg(test)]
pub(crate) fn set_supported(answer: Option<bool>) {
    OVERRIDE.with(|cell| cell.set(answer));
}

/// Whether this terminal takes OSC 8.
///
/// `RUSTBUCKET_HYPERLINKS=1` or `0` decides. Without it `FORCE_HYPERLINK` does, as in
/// other tools. Otherwise the terminal is looked up by what it sets in the
/// environment. Detection runs once.
pub fn supported() -> bool {
    if let Some(answer) = OVERRIDE.with(Cell::get) {
        return answer;
    }
    static DETECTED: OnceLock<bool> = OnceLock::new();
    *DETECTED.get_or_init(|| detect(|name| std::env::var(name).ok()))
}

fn detect(env: impl Fn(&str) -> Option<String>) -> bool {
    let flag = |name: &str| {
        env(name).map(|value| !matches!(value.trim(), "" | "0" | "false" | "no" | "off"))
    };
    if let Some(answer) = flag("RUSTBUCKET_HYPERLINKS").or_else(|| flag("FORCE_HYPERLINK")) {
        return answer;
    }
    if env("TERM").as_deref() == Some("dumb") {
        return false;
    }
    // A multiplexer repaints from its own screen. Only a recent tmux keeps the
    // link, and it says so with the terminal feature, not with a variable.
    if env("TMUX").is_some() || env("STY").is_some() {
        return false;
    }
    if env("KITTY_WINDOW_ID").is_some()
        || env("WT_SESSION").is_some()
        || env("WEZTERM_EXECUTABLE").is_some()
        || env("GHOSTTY_RESOURCES_DIR").is_some()
        || env("DOMTERM").is_some()
    {
        return true;
    }
    if let Some(program) = env("TERM_PROGRAM")
        && matches!(
            program.as_str(),
            "iTerm.app" | "WezTerm" | "vscode" | "ghostty" | "Hyper" | "Tabby" | "rio"
        )
    {
        return true;
    }
    if let Some(version) = env("VTE_VERSION").and_then(|v| v.parse::<u32>().ok())
        && version >= 5000
    {
        return true;
    }
    if let Some(term) = env("TERM") {
        return term.contains("kitty") || term.contains("ghostty") || term.contains("wezterm");
    }
    false
}

/// The URL as the sequence may carry it, or `None` for one that could end the
/// sequence early or smuggle another: control characters and spaces.
pub fn clean_url(url: &str) -> Option<&str> {
    let ok = !url.is_empty()
        && url.len() <= 2048
        && !url.chars().any(|c| c.is_control() || c.is_whitespace());
    ok.then_some(url)
}

/// Make the first `width` cells of the row at `area` a link to `url`. The
/// cells already hold the text.
///
/// A link of one cell takes the blank cell after it into its symbol, since a
/// symbol wider than one cell makes the diff skip the next cell. With no
/// blank cell there, the text stays plain.
pub fn mark(buffer: &mut Buffer, area: Rect, width: u16, url: &str) {
    let Some(url) = clean_url(url) else {
        return;
    };
    let width = width.min(area.width);
    if width == 0 {
        return;
    }
    let mut cells = width;
    let mut text = String::new();
    let mut x = area.x;
    let end = area.x + width;
    while x < end {
        let symbol = buffer[(x, area.y)].symbol();
        text.push_str(symbol);
        // The cell after a wide character is its blank other half.
        x += (symbol.width() as u16).max(1);
    }
    if cells == 1 {
        let next = area.x + 1;
        if next >= area.x + area.width || buffer[(next, area.y)].symbol() != " " {
            return;
        }
        text.push(' ');
        cells = 2;
    }
    buffer[(area.x, area.y)].set_symbol(&format!("{OPEN}{url}{BEL}{text}{CLOSE}"));
    for skipped in 1..cells {
        buffer[(area.x + skipped, area.y)].set_skip(true);
    }
}

/// Only the displayed text of an OSC 8 cell goes on the clipboard.
pub(crate) fn label(symbol: &str) -> Option<&str> {
    symbol
        .strip_prefix(OPEN)?
        .split_once(BEL)?
        .1
        .strip_suffix(CLOSE)
}

/// Whether `symbol` is a cell [`mark`] made: the sequence around one or two
/// printable characters, with nothing else a terminal would act on.
pub fn is_link_cell(symbol: &str) -> bool {
    let Some(rest) = symbol.strip_prefix(OPEN) else {
        return false;
    };
    let Some((url, rest)) = rest.split_once(BEL) else {
        return false;
    };
    let Some(shown) = rest.strip_suffix(CLOSE) else {
        return false;
    };
    clean_url(url).is_some() && !shown.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::CrosstermBackend;
    use ratatui::widgets::Paragraph;
    use ratatui::{Terminal, Viewport};

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn known_terminals_take_links_and_unknown_ones_do_not() {
        assert!(detect(env(&[("TERM_PROGRAM", "iTerm.app")])));
        assert!(detect(env(&[("TERM_PROGRAM", "WezTerm")])));
        assert!(detect(env(&[("KITTY_WINDOW_ID", "1")])));
        assert!(detect(env(&[("VTE_VERSION", "6800")])));
        assert!(detect(env(&[("TERM", "xterm-kitty")])));
        assert!(!detect(env(&[("VTE_VERSION", "4000")])));
        assert!(!detect(env(&[("TERM", "xterm-256color")])));
        assert!(!detect(env(&[])));
        assert!(!detect(env(&[("TERM", "dumb"), ("FORCE_HYPERLINK", "")])));
    }

    #[test]
    fn the_override_variables_decide_over_detection() {
        assert!(detect(env(&[("RUSTBUCKET_HYPERLINKS", "1")])));
        assert!(detect(env(&[("FORCE_HYPERLINK", "1")])));
        assert!(!detect(env(&[
            ("RUSTBUCKET_HYPERLINKS", "0"),
            ("TERM_PROGRAM", "WezTerm")
        ])));
        assert!(detect(env(&[
            ("RUSTBUCKET_HYPERLINKS", "1"),
            ("FORCE_HYPERLINK", "0")
        ])));
    }

    #[test]
    fn a_multiplexer_hides_a_terminal_that_takes_links() {
        assert!(!detect(env(&[
            ("TMUX", "/tmp/tmux-1/default,1,0"),
            ("TERM_PROGRAM", "WezTerm")
        ])));
    }

    #[test]
    fn a_url_that_could_break_out_of_the_sequence_is_refused() {
        assert_eq!(clean_url("https://a.test/x"), Some("https://a.test/x"));
        assert_eq!(clean_url(""), None);
        assert_eq!(clean_url("https://a.test/\x07evil"), None);
        assert_eq!(clean_url("https://a.test/\x1b]52;c;x"), None);
        assert_eq!(clean_url("https://a.test/ x"), None);
        assert_eq!(clean_url("https://a.test/\nx"), None);
    }

    #[test]
    fn only_the_cells_made_here_pass_for_links() {
        assert!(is_link_cell("\x1b]8;;https://a.test\x07ab\x1b]8;;\x07"));
        assert!(is_link_cell("\x1b]8;;https://a.test\x07你\x1b]8;;\x07"));
        assert!(!is_link_cell(
            "\x1b]8;;https://a.test\x07a\x1b[2Jb\x1b]8;;\x07"
        ));
        assert!(!is_link_cell("\x1b]52;c;eA==\x07"));
        assert!(!is_link_cell("\x1b"));
        assert!(!is_link_cell("a"));
    }

    /// The bytes ratatui writes for `text` drawn at the left of a row, with
    /// the cells from `x` to `x + width` marked as a link.
    fn written(text: &str, x: u16, width: u16, url: &str) -> String {
        let mut out = Vec::new();
        let backend = CrosstermBackend::new(&mut out);
        let mut terminal = Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 40, 1)),
            },
        )
        .unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(text), Rect::new(0, 0, 40, 1));
                mark(frame.buffer_mut(), Rect::new(x, 0, 40 - x, 1), width, url);
            })
            .unwrap();
        drop(terminal);
        String::from_utf8_lossy(&out).into_owned()
    }

    /// What a terminal shows after the sequences are taken out.
    fn visible(bytes: &str) -> String {
        let mut out = String::new();
        let mut chars = bytes.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                match chars.peek() {
                    Some(']') => {
                        for d in chars.by_ref() {
                            if d == BEL {
                                break;
                            }
                        }
                    }
                    Some('[') => {
                        for d in chars.by_ref() {
                            if d.is_ascii_alphabetic() {
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn a_marked_row_carries_the_sequence_and_all_of_its_text() {
        let bytes = written("see the docs", 4, 8, "https://a.test/d");
        assert!(bytes.contains("\x1b]8;;https://a.test/d\x07"), "{bytes:?}");
        assert!(bytes.contains("\x1b]8;;\x07"), "{bytes:?}");
        // The text outside the link and inside it both reach the terminal,
        // none of it cut off by a width the sequence inflated.
        let shown = visible(&bytes);
        // Blank cells that did not change are not written, so the space
        // before the link is not in the bytes.
        assert!(shown.contains("see"), "{shown:?}");
        assert!(shown.contains("the docs"), "{shown:?}");
    }

    #[test]
    fn the_text_after_a_link_is_still_drawn() {
        // The cell after a wide symbol is skipped by the diff, so the cell
        // after the link must not be the one skipped.
        let bytes = written("see the docs and more", 4, 8, "https://a.test/d");
        let shown = visible(&bytes);
        assert!(shown.contains("the docs"), "{shown:?}");
        assert!(shown.contains("and more"), "{shown:?}");
    }

    #[test]
    fn a_link_of_one_character_does_not_cost_its_neighbor() {
        let bytes = written("a b", 0, 1, "https://a.test");
        assert!(bytes.contains("\x1b]8;;https://a.test\x07"), "{bytes:?}");
        let shown = visible(&bytes);
        assert!(shown.contains('a') && shown.contains('b'), "{shown:?}");
        // With a character next to it instead of a blank, the text stays
        // plain.
        let bytes = written("ab", 0, 1, "https://a.test");
        assert!(!bytes.contains("\x1b]8;;"), "{bytes:?}");
        assert!(visible(&bytes).contains("ab"));
    }

    #[test]
    fn a_link_over_wide_characters_keeps_every_character() {
        let bytes = written("a你好b", 0, 6, "https://a.test");
        let shown = visible(&bytes);
        assert!(shown.contains("a你好b"), "{shown:?}");
    }
}
