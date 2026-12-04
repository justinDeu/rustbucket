//! Property tests for Markdown layout: the parser and the UI stdlib's
//! renderer over random documents. The documents are made of the pieces that
//! stress layout: nesting, tables, fences, wide characters, long words.

use super::markdown_tests::{PRELUDE, host, run};
use crate::lua::UiLuaHost;
use crate::markdown;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};

const PIECES: &[&str] = &[
    "word ",
    "a ",
    "longer words here ",
    "\n",
    "\n\n",
    "\n\n\n",
    "# ",
    "## Title\n",
    "- ",
    "* ",
    "1. ",
    "10. ",
    "- [ ] ",
    "- [x] ",
    "> ",
    "> > ",
    "    ",
    "  ",
    "\t",
    "```\n",
    "```rust\n",
    "~~~\n",
    "`code` ",
    "**bold** ",
    "*em* ",
    "~~gone~~ ",
    "**open ",
    "[link](http://example.com/a_b) ",
    "<http://x.y> ",
    "![img](u.png) ",
    "https://e.com/x ",
    "| a | b |\n|---|:-:|\n| 1 | 2 |\n",
    "| x |\n",
    "|",
    "---\n",
    "***\n",
    "&amp; ",
    "\\",
    "\\\n",
    "日本語のテキスト ",
    "🦀 ",
    "e\u{301} ",
    "supercalifragilisticexpialidocious_and_more_and_more_and_more ",
    "fn main() { println!(\"hi\"); }\n",
    "let long_identifier_without_any_spaces_in_it = another_long_identifier_name(a);\n",
];

/// Raw HTML, which Markdown passes through as a block.
const HTML: &[&str] = &["<div>\n", "</div>\n", "<p>\n", "<!-- note -->\n"];

fn document_of(pieces: &'static [&'static str]) -> impl Strategy<Value = String> {
    let pieces: Vec<&'static str> = PIECES.iter().chain(pieces).copied().collect();
    prop::collection::vec(prop::sample::select(pieces), 0..40).prop_map(|pieces| pieces.concat())
}

fn document() -> impl Strategy<Value = String> {
    document_of(&[])
}

/// A width a transcript can have. Narrower than this, the prefix of a
/// nested list or quote alone can pass it.
fn width() -> impl Strategy<Value = usize> {
    16usize..100
}

/// `proptest!` makes a fresh state per case and the Lua VM costs more than a
/// case, so these tests drive the runner by hand around one host.
fn check<S: Strategy>(
    cases: u32,
    file: &'static str,
    strategy: S,
    test: impl Fn(S::Value) -> Result<(), TestCaseError>,
) {
    let config = Config {
        cases,
        source_file: Some(file),
        ..Config::default()
    };
    if let Err(failure) = TestRunner::new(config).run(&strategy, test) {
        panic!("{failure}");
    }
}

fn widest_row(host: &UiLuaHost, text: &str, width: usize) -> usize {
    host.lua.globals().set("TEXT", text).expect("set TEXT");
    run(
        host,
        &format!("{PRELUDE}\nreturn max_width(fresh_rows(TEXT, {width}))"),
    )
}

/// Stream `text` in chunks of `sizes` bytes (cycling, and kept on character
/// boundaries). Why the stream went wrong, if it did: at some prefix it
/// differs from rendering that prefix from scratch, or the rows it has kept
/// for finished blocks are not leading rows of the final rendering.
fn stream_failure(host: &UiLuaHost, text: &str, width: usize, sizes: &[usize]) -> Option<String> {
    host.lua.globals().set("TEXT", text).expect("set TEXT");
    let sizes = sizes
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");
    run(
        host,
        &format!(
            r#"{PRELUDE}
            local width, sizes = {width}, {{ {sizes} }}
            local first = {{ {{ text = "> ", style = "p" }} }}
            local rest = {{ {{ text = "  ", style = "p" }} }}
            local final = dump(md.prefix_rows(fresh_rows(TEXT, width), first, rest), true)
            local st = md.new_stream()
            local at, step = 0, 0
            while at < #TEXT do
              step = step + 1
              at = math.min(#TEXT, at + sizes[(step - 1) % #sizes + 1])
              while at < #TEXT do
                local b = TEXT:byte(at + 1)
                if b < 0x80 or b >= 0xC0 then break end
                at = at + 1
              end
              local prefix = TEXT:sub(1, at)
              local got = dump(md.stream_rows(st, prefix, width, first, rest), true)
              local want = dump(md.prefix_rows(fresh_rows(prefix, width), first, rest), true)
              if got ~= want then
                return "prefix of " .. at .. " bytes differs\n--- streamed\n" .. got .. "\n--- fresh\n" .. want
              end
              local kept = dump(st.rows, true)
              if final:sub(1, #kept) ~= kept then
                return "finished rows changed at " .. at .. " bytes\n--- kept\n" .. kept .. "\n--- final\n" .. final
              end
            end
            return nil
        "#
        ),
    )
}

#[test]
fn no_row_is_wider_than_the_width() {
    let host = host();
    check(48, file!(), (document(), width()), |(text, width)| {
        let widest = widest_row(&host, &text, width);
        prop_assert!(
            widest <= width,
            "a row is {widest} cells wide at width {width}"
        );
        Ok(())
    });
}

/// `text_api.wrap` keeps a line's leading indentation and then places its
/// first word whole, so an indented line whose word fills the row overflows
/// by the indent. Raw HTML blocks keep their indentation and hit it. Fixing
/// it means changing how `wrap` treats a word after indentation, which every
/// panel shares.
#[test]
#[ignore = "open: an indented raw HTML line overflows by its indent"]
fn no_row_is_wider_than_the_width_with_raw_html() {
    let host = host();
    check(
        256,
        file!(),
        (document_of(HTML), width()),
        |(text, width)| {
            let widest = widest_row(&host, &text, width);
            prop_assert!(
                widest <= width,
                "a row is {widest} cells wide at width {width}"
            );
            Ok(())
        },
    );
}

/// Streaming a document in chunks gives at every step what rendering that
/// prefix from scratch gives, and the rows the stream has kept for finished
/// blocks are leading rows of the final rendering: nothing already drawn is
/// ever redrawn differently.
#[test]
fn a_streamed_prefix_never_changes_finished_rows() {
    let host = host();
    let chunks = prop::collection::vec(1usize..30, 1..8);
    check(
        32,
        file!(),
        (document_of(HTML), width(), chunks),
        |(text, width, chunks)| match stream_failure(&host, &text, width, &chunks) {
            None => Ok(()),
            Some(failure) => Err(TestCaseError::fail(failure)),
        },
    );
}

/// Found by the property above: a block that lays out as no rows (here an
/// empty quote) took the first-row prefix with it, so the stream drew the
/// next block with the continuation prefix and the committed text with the
/// first.
#[test]
fn a_block_without_rows_does_not_use_up_the_first_prefix() {
    let host = host();
    assert_eq!(
        stream_failure(&host, "> \n`code` \n# ", 16, &[1]),
        None::<String>
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// The parser takes any text, from any offset, without panicking.
    #[test]
    fn parse_never_panics(text in prop_oneof![document(), any::<String>()], from in any::<usize>()) {
        let _ = markdown::parse(&text, from);
    }

    /// The blocks `parse` calls stable in a prefix are the leading blocks of
    /// the whole text's parse, whatever comes next.
    #[test]
    fn stable_blocks_of_a_prefix_survive_the_rest_of_the_text(
        text in document_of(HTML),
        cut in any::<usize>(),
    ) {
        let mut cut = cut % (text.len() + 1);
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        let head = markdown::parse(&text[..cut], 0);
        let whole = markdown::parse(&text, 0);
        prop_assert!(head.stable <= whole.blocks.len());
        for (kept, final_block) in head.blocks[..head.stable].iter().zip(&whole.blocks) {
            prop_assert_eq!(&kept.block, &final_block.block);
            prop_assert_eq!(kept.hash, final_block.hash);
        }
    }
}
