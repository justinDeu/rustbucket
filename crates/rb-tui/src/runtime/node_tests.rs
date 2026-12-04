//! The render nodes a Lua script may return, from the table it writes to the
//! cells they paint: `link`, `tree`, `line.align`, `table.widths` and
//! `text.min_width`.

use super::*;
use crate::lua::render_node_from_lua_value;
use crate::render_tree::{RenderBudget, validate_render_tree};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;

/// The node `source` returns, parsed as the host parses a panel's result.
fn node(source: &str) -> RenderNode {
    try_node(source).unwrap_or_else(|e| panic!("{source}: {e}"))
}

fn try_node(source: &str) -> Result<RenderNode> {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua
        .load(format!("return {source}"))
        .eval()
        .expect("the chunk runs");
    let node = render_node_from_lua_value(value)?;
    validate_render_tree(&node, &RenderBudget::default()).map_err(|e| anyhow!("{e}"))?;
    Ok(node)
}

fn themes() -> ThemeRegistry {
    let mut registry = ThemeRegistry::default();
    let mut styles = BTreeMap::new();
    styles.insert(
        "pad".to_string(),
        crate::theme::UiStyle {
            bg: Some(crate::theme::UiColor::Hex("#ff0000".to_string())),
            ..Default::default()
        },
    );
    styles.insert(
        "hot".to_string(),
        crate::theme::UiStyle {
            fg: Some(crate::theme::UiColor::Hex("#00ff00".to_string())),
            ..Default::default()
        },
    );
    registry
        .register(crate::theme::UiTheme {
            id: "t".to_string(),
            palette: BTreeMap::new(),
            styles,
            links: Default::default(),
            source: "test".to_string(),
            ..Default::default()
        })
        .unwrap();
    registry.set_active("t").unwrap();
    registry
}

fn paint(node: RenderNode, width: u16, height: u16) -> Buffer {
    let themes = themes();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            render_node_into_styled(node, frame, frame.area(), &themes);
            render::scrub_control_cells(frame.buffer_mut());
        })
        .unwrap();
    terminal.backend().buffer().clone()
}

fn row(buffer: &Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect::<String>()
}

fn rows(buffer: &Buffer) -> Vec<String> {
    (0..buffer.area.height)
        .map(|y| row(buffer, y).trim_end().to_string())
        .collect()
}

/// A cell's text with the OSC 8 sequences taken out.
fn without_links(symbol: &str) -> String {
    let mut out = String::new();
    let mut rest = symbol;
    while let Some(start) = rest.find("\x1b]8;;") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 5..];
        rest = match after.find('\x07') {
            Some(end) => &after[end + 1..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

// --- text min_width -----------------------------------------------------

#[test]
fn a_text_with_min_width_pads_every_line() {
    assert_eq!(
        render::pad_lines("ab\nc\n\u{4f60}".to_string(), Some(4)),
        "ab  \nc   \n\u{4f60}  "
    );
    assert_eq!(render::pad_lines("ab".to_string(), None), "ab");
    assert_eq!(render::pad_lines("abcdef".to_string(), Some(3)), "abcdef");
}

#[test]
fn a_span_with_min_width_pads_inside_its_line() {
    let buffer = paint(
        node(
            r#"{ kind = "line", spans = {
                { text = "a", min_width = 4 },
                { text = "b" },
            } }"#,
        ),
        8,
        1,
    );
    assert_eq!(row(&buffer, 0).trim_end(), "a   b");
}

#[test]
fn a_child_with_min_width_takes_that_much_of_an_even_split() {
    // Even shares of 12 cells are 6 each. The first child asks for 10.
    let buffer = paint(
        node(
            r#"{ kind = "hstack", children = {
                { kind = "text", text = "A", min_width = 10 },
                { kind = "text", text = "B" },
            } }"#,
        ),
        12,
        1,
    );
    assert_eq!(row(&buffer, 0).trim_end(), "A         B");
}

#[test]
fn minimums_that_do_not_fit_share_the_width_by_their_size() {
    let children = [
        node(r#"{ kind = "text", text = "A", min_width = 30 }"#),
        node(r#"{ kind = "text", text = "B", min_width = 10 }"#),
    ];
    let widths = render::even_widths_with_minimums(&children, 20);
    assert_eq!(widths.iter().map(|w| u32::from(*w)).sum::<u32>(), 20);
    assert!(widths[0] > widths[1], "{widths:?}");
}

#[test]
fn an_even_split_without_minimums_is_unchanged() {
    let children = [
        node(r#"{ kind = "text", text = "A" }"#),
        node(r#"{ kind = "text", text = "B" }"#),
        node(r#"{ kind = "text", text = "C" }"#),
    ];
    assert_eq!(
        render::even_widths_with_minimums(&children, 31),
        [10, 10, 10]
    );
}

// --- line align ----------------------------------------------------------

#[test]
fn a_line_aligns_its_spans_inside_its_area() {
    let line = |align: &str| {
        node(&format!(
            r#"{{ kind = "line", align = "{align}", spans = {{ {{ text = "abc" }} }} }}"#
        ))
    };
    assert_eq!(row(&paint(line("left"), 9, 1), 0), "abc      ");
    assert_eq!(row(&paint(line("center"), 9, 1), 0), "   abc   ");
    assert_eq!(row(&paint(line("right"), 9, 1), 0), "      abc");
}

#[test]
fn a_line_with_no_align_sits_left() {
    let buffer = paint(node(r#"{ kind = "line", spans = { "abc" } }"#), 9, 1);
    assert_eq!(row(&buffer, 0), "abc      ");
}

#[test]
fn an_unknown_align_is_an_error_naming_it() {
    let err = try_node(r#"{ kind = "line", align = "middle", spans = {} }"#).unwrap_err();
    assert!(err.to_string().contains("middle"), "{err}");
}

// --- table widths ----------------------------------------------------------

#[test]
fn table_widths_set_the_columns() {
    let table = node(
        r#"{ kind = "table",
             widths = { "fixed:6", "grow:1" },
             headers = { "name", "detail" },
             rows = { { "alpha", "first row" }, { "beta", "second" } } }"#,
    );
    let shown = rows(&paint(table, 20, 3));
    // A column of 6 cells and one space between it and the next.
    assert_eq!(shown[0], "name   detail");
    assert_eq!(shown[1], "alpha  first row");
    assert_eq!(shown[2], "beta   second");
}

#[test]
fn a_cell_wider_than_its_column_is_cut_with_an_ellipsis() {
    let table = node(
        r#"{ kind = "table", widths = { "fixed:5", "fixed:5" },
             rows = { { "abcdefgh", "xy" } } }"#,
    );
    assert_eq!(rows(&paint(table, 20, 1))[0], "abcd\u{2026} xy");
}

#[test]
fn percent_widths_split_the_area() {
    let table = node(
        r#"{ kind = "table", widths = { "percent:50", "percent:50" },
             rows = { { "left", "right" } } }"#,
    );
    let shown = row(&paint(table, 21, 1), 0);
    assert!(shown.starts_with("left"), "{shown:?}");
    // The second column starts past the first half.
    assert!(shown.find("right").unwrap() >= 10, "{shown:?}");
}

#[test]
fn a_table_without_widths_keeps_the_joined_cells() {
    let table = node(r#"{ kind = "table", rows = { { "a", "b" } } }"#);
    assert_eq!(rows(&paint(table, 10, 1))[0], "a | b");
}

#[test]
fn a_bad_width_is_an_error() {
    let err = try_node(r#"{ kind = "table", widths = { "wide" }, rows = {} }"#).unwrap_err();
    assert!(err.to_string().contains("wide"), "{err}");
}

// --- tree ------------------------------------------------------------------

#[test]
fn a_tree_shows_its_open_nodes_indented() {
    let tree = node(
        r#"{ kind = "tree", label = "root", children = {
              { label = "src", children = { { label = "main.rs" }, { label = "lib.rs" } } },
              { label = "docs", open = false, children = { { label = "hidden.md" } } },
              { label = "Cargo.toml" },
            } }"#,
    );
    assert_eq!(
        rows(&paint(tree, 24, 8)),
        [
            "\u{25be} root",
            "  \u{25be} src",
            "      main.rs",
            "      lib.rs",
            "  \u{25b8} docs",
            "    Cargo.toml",
            "",
            "",
        ]
    );
}

#[test]
fn a_closed_root_hides_everything_below_it() {
    let tree = node(
        r#"{ kind = "tree", label = "root", open = false,
             children = { { label = "child" } } }"#,
    );
    assert_eq!(rows(&paint(tree, 12, 2)), ["\u{25b8} root", ""]);
}

#[test]
fn a_tree_label_takes_the_nodes_style() {
    let tree = node(r#"{ kind = "tree", label = "root", style = "hot" }"#);
    let buffer = paint(tree, 12, 1);
    assert_eq!(buffer[(2, 0)].fg, Color::Rgb(0, 255, 0));
}

#[test]
fn a_tree_row_count_follows_what_is_open() {
    let open = node(
        r#"{ kind = "tree", label = "a", children = { { label = "b", children = { { label = "c" } } } } }"#,
    );
    let closed = node(
        r#"{ kind = "tree", label = "a", children = { { label = "b", open = false, children = { { label = "c" } } } } }"#,
    );
    assert_eq!(render::preferred_height(&open, 20), 3);
    assert_eq!(render::preferred_height(&closed, 20), 2);
}

#[test]
fn a_tree_that_holds_itself_is_an_error() {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua
        .load(r#"local t = { kind = "tree", label = "loop" }; t.children = { t }; return t"#)
        .eval()
        .unwrap();
    let err = render_node_from_lua_value(value).unwrap_err();
    assert!(err.to_string().contains("deeper"), "{err}");
}

#[test]
fn a_tree_child_that_is_not_a_node_is_an_error() {
    let err = try_node(r#"{ kind = "tree", label = "a", children = { 3 } }"#).unwrap_err();
    assert!(err.to_string().contains("tree"), "{err}");
}

// --- link ------------------------------------------------------------------

const LINK: &str =
    r#"{ kind = "link", text = "the docs", url = "https://example.test/docs", style = "hot" }"#;

#[test]
fn a_link_is_plain_text_where_the_terminal_does_not_take_links() {
    crate::hyperlink::set_supported(Some(false));
    let buffer = paint(node(LINK), 20, 1);
    assert_eq!(row(&buffer, 0).trim_end(), "the docs");
    assert!(
        buffer.content.iter().all(|c| !c.symbol().contains('\x1b')),
        "no escape sequence reaches a terminal that may print it"
    );
    assert_eq!(buffer[(0, 0)].fg, Color::Rgb(0, 255, 0));
    crate::hyperlink::set_supported(None);
}

#[test]
fn a_link_carries_osc_8_where_the_terminal_takes_links() {
    crate::hyperlink::set_supported(Some(true));
    let buffer = paint(node(LINK), 20, 1);
    let joined: String = buffer.content.iter().map(|c| c.symbol()).collect();
    assert!(
        joined.contains("\x1b]8;;https://example.test/docs\x07"),
        "{joined:?}"
    );
    assert!(joined.contains("\x1b]8;;\x07"), "{joined:?}");
    // The sequence rides in the cells and the text is all there. A pair of
    // characters sits in one cell and the cell after it is not drawn.
    let mut text = String::new();
    let mut x = 0;
    while x < buffer.area.width {
        let symbol = buffer[(x, 0)].symbol();
        let shown = without_links(symbol);
        x += if crate::hyperlink::is_link_cell(symbol) && shown.chars().count() == 2 {
            2
        } else {
            1
        };
        text.push_str(&shown);
    }
    assert_eq!(text.trim_end(), "the docs");
    crate::hyperlink::set_supported(None);
}

#[test]
fn a_link_cell_survives_the_scrub_and_other_control_cells_do_not() {
    crate::hyperlink::set_supported(Some(true));
    let mut buffer = paint(node(LINK), 20, 1);
    let before: Vec<String> = buffer
        .content
        .iter()
        .map(|c| c.symbol().to_string())
        .collect();
    render::scrub_control_cells(&mut buffer);
    let after: Vec<String> = buffer
        .content
        .iter()
        .map(|c| c.symbol().to_string())
        .collect();
    assert_eq!(before, after);

    buffer[(15, 0)].set_symbol("\x1b]52;c;eA==\x07");
    render::scrub_control_cells(&mut buffer);
    assert_eq!(buffer[(15, 0)].symbol(), " ");
    crate::hyperlink::set_supported(None);
}

#[test]
fn a_link_url_with_a_control_character_stays_plain_text() {
    crate::hyperlink::set_supported(Some(true));
    let buffer = paint(
        node(r#"{ kind = "link", text = "x", url = "https://a.test/\7evil" }"#),
        10,
        1,
    );
    assert!(buffer.content.iter().all(|c| !c.symbol().contains('\x1b')));
    assert_eq!(row(&buffer, 0).trim_end(), "x");
    crate::hyperlink::set_supported(None);
}

#[test]
fn a_link_longer_than_its_area_is_cut() {
    crate::hyperlink::set_supported(Some(false));
    let buffer = paint(
        node(r#"{ kind = "link", text = "abcdefghij", url = "https://a.test" }"#),
        6,
        1,
    );
    assert_eq!(row(&buffer, 0), "abcde\u{2026}");
    crate::hyperlink::set_supported(None);
}

#[test]
fn a_link_needs_its_text_and_its_url() {
    let no_url = try_node(r#"{ kind = "link", text = "x" }"#).unwrap_err();
    assert!(no_url.to_string().contains("url"), "{no_url}");
    let no_text = try_node(r#"{ kind = "link", url = "https://a.test" }"#).unwrap_err();
    assert!(no_text.to_string().contains("text"), "{no_text}");
}

#[test]
fn a_link_in_a_stack_takes_one_row() {
    crate::hyperlink::set_supported(Some(false));
    let stack = node(
        r#"{ kind = "vstack", children = {
              { kind = "link", text = "one", url = "https://a.test" },
              { kind = "text", text = "two" },
            } }"#,
    );
    assert_eq!(rows(&paint(stack, 10, 2)), ["one", "two"]);
    crate::hyperlink::set_supported(None);
}

// --- floats in constrained stacks ----------------------------------------------

#[test]
fn a_float_in_a_constrained_stack_is_drawn_above_the_siblings_after_it() {
    // The float sits in the first column and reaches over the second. The
    // second column's text is painted after the first's, so a float drawn on
    // the spot would be covered by it.
    let node = node(
        r#"{ kind = "hstack", constraints = { "fixed:6", "grow:1" }, children = {
             { kind = "vstack", children = {
               { kind = "float", anchor = "top_left", width = 14, height = 1, z = 1,
                 child = { kind = "text", text = "FLOAT-OVER-ALL" } },
             } },
             { kind = "text", text = "second column text" },
           } }"#,
    );
    let buffer = paint(node, 30, 2);
    assert_eq!(&row(&buffer, 0)[..14], "FLOAT-OVER-ALL");
}

#[test]
fn floats_of_a_constrained_vstack_keep_their_order_by_z() {
    let node = node(
        r#"{ kind = "vstack", constraints = { "fixed:1", "fixed:1" }, children = {
             { kind = "float", anchor = "top_left", width = 4, height = 1, z = 9,
               child = { kind = "text", text = "TOP" } },
             { kind = "float", anchor = "top_left", width = 4, height = 1, z = 1,
               child = { kind = "text", text = "low" } },
           } }"#,
    );
    let buffer = paint(node, 10, 2);
    // Both floats land on row 0 and row 1 of their own contexts, and the high
    // one is drawn last wherever they meet.
    assert!(row(&buffer, 0).starts_with("TOP"), "{:?}", rows(&buffer));
    assert!(row(&buffer, 1).starts_with("low"), "{:?}", rows(&buffer));
}

// --- text is cleaned before it is painted ----------------------------------------

#[test]
fn escape_sequences_and_tabs_do_not_reach_the_cells() {
    let text = node(r#"{ kind = "text", text = "\27[31mred\27[0m\tafter" }"#);
    assert_eq!(rows(&paint(text, 20, 1))[0], "red    after");
    let line = node(r#"{ kind = "line", spans = { { text = "\27]0;title\7ok" } } }"#);
    assert_eq!(rows(&paint(line, 20, 1))[0], "ok");
    let table = node(r#"{ kind = "table", rows = { { "a\27[1mb" } } }"#);
    assert_eq!(rows(&paint(table, 20, 1))[0], "ab");
    let tree = node(r#"{ kind = "tree", label = "x\27[2Jy" }"#);
    assert_eq!(rows(&paint(tree, 20, 1))[0], "  xy");
}
