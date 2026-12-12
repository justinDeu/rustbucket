//! Window chrome, card chrome and backdrops: the cells they paint, and the
//! render node fields they read (`id`, `line.fill`, card `title_pos`,
//! `footer_pos` and `padding`).

use super::overlay::{Backdrop, WinChrome, paint_backdrop, paint_window};
use super::*;
use crate::lua::render_node_from_lua_value;
use crate::render_tree::{LineAlign, LineNode, RenderBudget, TextNode, validate_render_tree};
use crate::theme::{UiColor, UiStyle, UiTheme};
use crate::win_geometry::{Padding, WinBorder, WinRects, chrome_rects};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};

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

fn style(fg: Option<&str>, bg: Option<&str>) -> UiStyle {
    UiStyle {
        fg: fg.map(|c| UiColor::Hex(c.into())),
        bg: bg.map(|c| UiColor::Hex(c.into())),
        ..Default::default()
    }
}

/// A theme with RGB colors, the stand-ins the `ui.*` chrome names fall back
/// to, and a backdrop.
fn themes() -> ThemeRegistry {
    let mut registry = ThemeRegistry::default();
    let styles = BTreeMap::from([
        ("body.dim".to_string(), style(Some("#0000ff"), None)),
        ("body.em".to_string(), style(Some("#ffff00"), None)),
        ("command.key".to_string(), style(Some("#808080"), None)),
        ("ui.normal".to_string(), style(None, Some("#101010"))),
        ("ui.backdrop".to_string(), style(None, Some("#000000"))),
        (
            "ui.border.focus".to_string(),
            UiStyle {
                bold: true,
                ..Default::default()
            },
        ),
        ("hot".to_string(), style(Some("#ff0000"), None)),
        ("base".to_string(), style(Some("#c8c8c8"), Some("#646464"))),
    ]);
    registry
        .register(UiTheme {
            id: "t".into(),
            palette: BTreeMap::new(),
            styles,
            links: Default::default(),
            source: "test".into(),
            ..Default::default()
        })
        .unwrap();
    registry.set_active("t").unwrap();
    // The window chrome's groups, as `rb.ui.hl_defaults` declares them at
    // run time: the theme above defines none of them.
    for (name, target) in [
        ("ui.border", "body.dim"),
        ("ui.title", "body.em"),
        ("ui.footer", "body.dim"),
        ("ui.key", "command.key"),
    ] {
        registry
            .hl_set(
                name,
                Some(crate::theme::HlEntry::Link(target.to_string())),
                true,
            )
            .unwrap();
    }
    registry
}

fn draw(width: u16, height: u16, paint: impl FnOnce(&mut ratatui::Frame)) -> Buffer {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(paint).unwrap();
    terminal.backend().buffer().clone()
}

fn paint_node(node: RenderNode, width: u16, height: u16) -> Buffer {
    let themes = themes();
    draw(width, height, |frame| {
        render_node_into_styled(node, frame, frame.area(), &themes)
    })
}

fn rows(buffer: &Buffer) -> Vec<String> {
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

fn line(text: &str) -> LineNode {
    LineNode {
        id: None,
        spans: vec![TextNode {
            fg: None,
            bg: None,
            id: None,
            text: text.into(),
            style: None,
            min_width: None,
            caret: false,
        }],
        style: None,
        align: LineAlign::Left,
        fill: None,
    }
}

fn chrome<'a>(border: &'a WinBorder) -> WinChrome<'a> {
    WinChrome {
        border,
        title: None,
        title_pos: LineAlign::Left,
        footer: None,
        footer_pos: LineAlign::Left,
        normal: "ui.normal",
        border_style: "ui.border",
        title_style: "ui.title",
        footer_style: "ui.footer",
        focused: false,
        focus_border: None,
        padded: false,
    }
}

fn window(
    width: u16,
    height: u16,
    rects: WinRects,
    chrome: &WinChrome,
    themes: &ThemeRegistry,
) -> Buffer {
    draw(width, height, |frame| {
        frame.render_widget(
            ratatui::widgets::Paragraph::new("x".repeat(usize::from(width * height)))
                .wrap(ratatui::widgets::Wrap { trim: false }),
            frame.area(),
        );
        paint_window(frame, &rects, chrome, themes);
    })
}

// ---- window chrome --------------------------------------------------------

#[test]
fn a_window_clears_its_rect_and_draws_title_and_footer_on_the_border() {
    let themes = themes();
    let border = WinBorder::Rounded;
    let title = line("hi");
    let footer = line("q close");
    let mut c = chrome(&border);
    c.title = Some(&title);
    c.footer = Some(&footer);
    c.footer_pos = LineAlign::Right;
    let rects = chrome_rects(
        Rect::new(1, 1, 16, 4),
        &border,
        Padding::default(),
        true,
        true,
    );
    let buffer = window(18, 6, rects, &c, &themes);
    assert_eq!(
        rows(&buffer),
        vec![
            "xxxxxxxxxxxxxxxxxx",
            "x╭ hi ──────────╮x",
            "x│              │x",
            "x│              │x",
            "x╰───── q close ╯x",
            "xxxxxxxxxxxxxxxxxx",
        ]
    );
    // `ui.border` and `ui.footer` fall back to `body.dim`, `ui.title` to
    // `body.em`; `ui.normal` fills.
    assert_eq!(buffer[(1, 1)].fg, Color::Rgb(0, 0, 255));
    // The rounded border leaves the background around the window, which
    // here has none; the inside takes the fill.
    assert_eq!(buffer[(1, 1)].bg, Color::Reset);
    assert_eq!(buffer[(2, 1)].bg, Color::Reset);
    assert_eq!(buffer[(2, 2)].bg, Color::Rgb(16, 16, 16));
    assert_eq!(buffer[(4, 1)].fg, Color::Rgb(255, 255, 0));
    assert_eq!(buffer[(8, 4)].fg, Color::Rgb(0, 0, 255));
    assert_eq!(buffer[(5, 2)].bg, Color::Rgb(16, 16, 16));
}

#[test]
fn title_pos_centers_and_right_aligns_on_the_edge() {
    let themes = themes();
    let border = WinBorder::Plain;
    let title = line("ab");
    let mut c = chrome(&border);
    c.title = Some(&title);
    let rects = chrome_rects(
        Rect::new(0, 0, 12, 3),
        &border,
        Padding::default(),
        true,
        false,
    );
    c.title_pos = LineAlign::Center;
    assert_eq!(rows(&window(12, 3, rects, &c, &themes))[0], "┌─── ab ───┐");
    c.title_pos = LineAlign::Right;
    assert_eq!(rows(&window(12, 3, rects, &c, &themes))[0], "┌────── ab ┐");
}

#[test]
fn a_long_title_ends_in_an_ellipsis_inside_the_corners() {
    let themes = themes();
    let border = WinBorder::Double;
    let title = line("a very long title indeed");
    let mut c = chrome(&border);
    c.title = Some(&title);
    let rects = chrome_rects(
        Rect::new(0, 0, 12, 3),
        &border,
        Padding::default(),
        true,
        false,
    );
    assert_eq!(rows(&window(12, 3, rects, &c, &themes))[0], "╔ a very l…╗");
}

#[test]
fn a_title_of_styled_spans_keeps_each_style_over_the_title_style() {
    let themes = themes();
    let border = WinBorder::Rounded;
    let mut title = line("ok ");
    title.spans.push(TextNode {
        fg: None,
        bg: None,
        id: None,
        text: "err".into(),
        style: Some("hot".into()),
        min_width: None,
        caret: false,
    });
    let mut c = chrome(&border);
    c.title = Some(&title);
    let rects = chrome_rects(
        Rect::new(0, 0, 14, 3),
        &border,
        Padding::default(),
        true,
        false,
    );
    let buffer = window(14, 3, rects, &c, &themes);
    assert_eq!(rows(&buffer)[0], "╭ ok err ────╮");
    assert_eq!(buffer[(2, 0)].fg, Color::Rgb(255, 255, 0));
    assert_eq!(buffer[(5, 0)].fg, Color::Rgb(255, 0, 0));
}

#[test]
fn a_borderless_window_puts_its_title_and_footer_on_rows_of_their_own() {
    let themes = themes();
    let border = WinBorder::None;
    let title = line("head");
    let footer = line("foot");
    let mut c = chrome(&border);
    c.title = Some(&title);
    c.footer = Some(&footer);
    c.title_pos = LineAlign::Center;
    let rects = chrome_rects(
        Rect::new(0, 0, 10, 4),
        &border,
        Padding::default(),
        true,
        true,
    );
    assert_eq!(rects.inner, Rect::new(0, 1, 10, 2));
    assert_eq!(
        rows(&window(10, 4, rects, &c, &themes)),
        vec!["   head", "", "", "foot"]
    );
}

#[test]
fn custom_border_chars_follow_nvim_order_and_empty_sides_drop() {
    let themes = themes();
    let border = WinBorder::Custom(Box::new(
        ["+", "-", "+", "|", "+", "-", "+", "|"].map(String::from),
    ));
    let rects = chrome_rects(
        Rect::new(0, 0, 6, 3),
        &border,
        Padding::default(),
        false,
        false,
    );
    assert_eq!(
        rows(&window(6, 3, rects, &chrome(&border), &themes)),
        vec!["+----+", "|    |", "+----+"]
    );
    // No left or right side: the rows run edge to edge, no corners.
    let border = WinBorder::Custom(Box::new(
        ["", "=", "", "", "", "=", "", ""].map(String::from),
    ));
    let rects = chrome_rects(
        Rect::new(0, 0, 6, 3),
        &border,
        Padding::default(),
        false,
        false,
    );
    assert_eq!(
        rows(&window(6, 3, rects, &chrome(&border), &themes)),
        vec!["======", "", "======"]
    );
    // A glyph wider than a cell, or a control, paints as a blank.
    let border = WinBorder::Custom(Box::new(
        ["\u{4f60}", "-", "\x1b", "|", "+", "-", "+", "|"].map(String::from),
    ));
    let rects = chrome_rects(
        Rect::new(0, 0, 4, 3),
        &border,
        Padding::default(),
        false,
        false,
    );
    assert_eq!(
        rows(&window(4, 3, rects, &chrome(&border), &themes))[0],
        " --"
    );
}

#[test]
fn a_focused_window_adds_the_focus_style_to_its_border() {
    let themes = themes();
    let border = WinBorder::Plain;
    let mut c = chrome(&border);
    let rects = chrome_rects(
        Rect::new(0, 0, 6, 3),
        &border,
        Padding::default(),
        false,
        false,
    );
    assert!(
        !window(6, 3, rects, &c, &themes)[(0, 0)]
            .modifier
            .contains(Modifier::BOLD)
    );
    c.focused = true;
    let cell = window(6, 3, rects, &c, &themes)[(0, 0)].clone();
    assert!(cell.modifier.contains(Modifier::BOLD));
    assert_eq!(cell.fg, Color::Rgb(0, 0, 255));
}

#[test]
fn a_window_past_the_frame_paints_only_what_is_on_it() {
    let themes = themes();
    let border = WinBorder::Rounded;
    let rects = chrome_rects(
        Rect::new(4, 1, 10, 5),
        &border,
        Padding::default(),
        false,
        false,
    );
    let buffer = window(8, 3, rects, &chrome(&border), &themes);
    assert_eq!(rows(&buffer)[1], "xxxx╭───");
}

#[test]
fn the_border_of_a_rounded_window_keeps_the_background_around_it() {
    let themes = themes();
    let around = Color::Rgb(100, 100, 100);
    let draw_with = |border: &WinBorder| {
        let rects = chrome_rects(
            Rect::new(1, 1, 6, 4),
            border,
            Padding::default(),
            false,
            false,
        );
        colored(8, 6, |frame| {
            paint_window(frame, &rects, &chrome(border), &themes);
        })
    };
    let buffer = draw_with(&WinBorder::Rounded);
    for (x, y) in [(1, 1), (6, 1), (6, 4), (1, 4)] {
        assert_eq!(buffer[(x, y)].bg, around, "corner {x},{y}");
    }
    // The thin lines of the straight edges cover half their cell, so the
    // fill must not reach past them either: top, bottom, left and right.
    for (x, y) in [(3, 1), (4, 1), (3, 4), (1, 2), (1, 3), (6, 2), (6, 3)] {
        assert_eq!(buffer[(x, y)].bg, around, "edge {x},{y}");
    }
    // The inside takes the window's fill.
    for (x, y) in [(2, 2), (3, 2), (5, 3)] {
        assert_eq!(buffer[(x, y)].bg, Color::Rgb(16, 16, 16), "cell {x},{y}");
    }
    // A square border has no arc to leave a gap, so it keeps the fill.
    let buffer = draw_with(&WinBorder::Plain);
    assert_eq!(buffer[(1, 1)].bg, Color::Rgb(16, 16, 16));
    assert_eq!(buffer[(3, 1)].bg, Color::Rgb(16, 16, 16));
}

#[test]
fn an_empty_rect_has_no_border_to_restore() {
    use super::overlay::BorderUnder;
    let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 4));
    for rect in [
        Rect::new(1, 1, 0, 3),
        Rect::new(1, 1, 3, 0),
        Rect::default(),
    ] {
        let under = BorderUnder::of(&buffer, rect);
        under.restore_outside(&mut buffer, &WinBorder::Rounded);
    }
}

#[test]
fn a_blended_window_moves_its_colors_toward_the_cells_under_it() {
    use super::overlay::{blend_toward, cells_under};
    let themes = themes();
    let border = WinBorder::Rounded;
    let rects = chrome_rects(
        Rect::new(1, 1, 6, 4),
        &border,
        Padding::default(),
        false,
        false,
    );
    let blended = |percent: u8| {
        colored(8, 6, |frame| {
            let under = cells_under(frame.buffer_mut(), rects.outer);
            paint_window(frame, &rects, &chrome(&border), &themes);
            blend_toward(frame.buffer_mut(), rects.outer, &under, percent);
        })
    };
    // Halfway: the window's fill (16) toward the screen's (100), and the
    // border's blue toward the same gray.
    let half = blended(50);
    assert_eq!(half[(3, 2)].bg, Color::Rgb(58, 58, 58));
    assert_eq!(half[(3, 1)].fg, Color::Rgb(50, 50, 178));
    // Nothing outside the window moves.
    assert_eq!(half[(0, 0)].bg, Color::Rgb(100, 100, 100));
    // At 100 the window is gone: the cells are the ones under it.
    let gone = blended(100);
    for (x, y) in [(1, 1), (3, 2), (6, 4)] {
        assert_eq!(gone[(x, y)], colored(8, 6, |_| {})[(x, y)]);
    }
}

#[test]
fn a_blend_leaves_colors_it_cannot_move_over_a_ground_without_rgb() {
    use super::overlay::{blend_toward, cells_under};
    let themes = themes();
    let border = WinBorder::Rounded;
    let rects = chrome_rects(
        Rect::new(1, 1, 6, 4),
        &border,
        Padding::default(),
        false,
        false,
    );
    // The text under the window sits on the terminal's own background.
    let buffer = draw(8, 6, |frame| {
        let under = cells_under(frame.buffer_mut(), rects.outer);
        paint_window(frame, &rects, &chrome(&border), &themes);
        blend_toward(frame.buffer_mut(), rects.outer, &under, 50);
    });
    assert_eq!(buffer[(3, 2)].bg, Color::Rgb(16, 16, 16));
    assert_eq!(buffer[(3, 1)].fg, Color::Rgb(0, 0, 255));
}

// ---- backdrop -------------------------------------------------------------

fn colored(width: u16, height: u16, paint: impl FnOnce(&mut ratatui::Frame)) -> Buffer {
    draw(width, height, |frame| {
        let area = frame.area();
        frame.render_widget(
            ratatui::widgets::Paragraph::new("abcdefgh".repeat(4)).style(
                ratatui::style::Style::default()
                    .fg(Color::Rgb(200, 100, 0))
                    .bg(Color::Rgb(100, 100, 100)),
            ),
            area,
        );
        paint(frame)
    })
}

#[test]
fn a_dim_backdrop_blends_rgb_cells_toward_the_backdrop_background() {
    let themes = themes();
    let buffer = colored(4, 2, |frame| {
        let area = frame.area();
        paint_backdrop(
            frame,
            area,
            &Backdrop::Dim(50),
            "ui.backdrop",
            Some(Rect::new(0, 1, 2, 1)),
            &themes,
        );
    });
    assert_eq!(buffer[(0, 0)].fg, Color::Rgb(100, 50, 0));
    assert_eq!(buffer[(0, 0)].bg, Color::Rgb(50, 50, 50));
    assert!(!buffer[(0, 0)].modifier.contains(Modifier::DIM));
    // The kept rect (the approval card) is untouched.
    assert_eq!(buffer[(1, 1)].fg, Color::Rgb(200, 100, 0));
    assert_eq!(buffer[(2, 1)].fg, Color::Rgb(100, 50, 0));
}

#[test]
fn a_dim_backdrop_falls_back_to_dim_without_rgb() {
    let themes = themes();
    // No RGB backdrop background: every cell gets DIM.
    let buffer = colored(4, 2, |frame| {
        let area = frame.area();
        paint_backdrop(frame, area, &Backdrop::Dim(40), "missing", None, &themes);
    });
    assert!(buffer[(0, 0)].modifier.contains(Modifier::DIM));
    assert_eq!(buffer[(0, 0)].fg, Color::Rgb(200, 100, 0));
    // A palette color under an RGB backdrop cannot blend: it dims instead.
    let buffer = draw(3, 1, |frame| {
        let area = frame.area();
        frame.render_widget(
            ratatui::widgets::Paragraph::new("abc")
                .style(ratatui::style::Style::default().fg(Color::Indexed(3))),
            area,
        );
        paint_backdrop(
            frame,
            area,
            &Backdrop::Dim(40),
            "ui.backdrop",
            None,
            &themes,
        );
    });
    assert!(buffer[(0, 0)].modifier.contains(Modifier::DIM));
    assert_eq!(buffer[(0, 0)].fg, Color::Indexed(3));
}

#[test]
fn a_style_backdrop_lays_the_style_over_every_cell_but_the_kept_rect() {
    let themes = themes();
    let buffer = colored(4, 2, |frame| {
        let area = frame.area();
        paint_backdrop(
            frame,
            area,
            &Backdrop::Style("base".into()),
            "ui.backdrop",
            Some(Rect::new(3, 0, 1, 2)),
            &themes,
        );
    });
    assert_eq!(buffer[(0, 0)].fg, Color::Rgb(200, 200, 200));
    assert_eq!(buffer[(0, 0)].bg, Color::Rgb(100, 100, 100));
    assert_eq!(buffer[(3, 0)].fg, Color::Rgb(200, 100, 0));
    assert_eq!(buffer[(0, 0)].symbol(), "a");
}

#[test]
fn a_backdrop_only_touches_the_screen_rect_it_is_given() {
    let themes = themes();
    let buffer = colored(4, 2, |frame| {
        paint_backdrop(
            frame,
            Rect::new(0, 0, 2, 1),
            &Backdrop::Dim(100),
            "ui.backdrop",
            None,
            &themes,
        );
        paint_backdrop(
            frame,
            Rect::new(0, 0, 0, 0),
            &Backdrop::None,
            "",
            None,
            &themes,
        );
    });
    assert_eq!(buffer[(0, 0)].fg, Color::Rgb(0, 0, 0));
    assert_eq!(buffer[(2, 0)].fg, Color::Rgb(200, 100, 0));
}

// ---- card nodes on the shared chrome -------------------------------------

#[test]
fn a_card_title_and_footer_take_their_pos() {
    let buffer = paint_node(
        node(
            r#"{ kind = "card", title = "T", footer = "F", title_pos = "center",
                 footer_pos = "right", border = "rounded", children = { "body" } }"#,
        ),
        9,
        3,
    );
    assert_eq!(rows(&buffer), vec!["╭───T───╮", "│body   │", "╰──────F╯"]);
}

#[test]
fn a_card_with_padding_insets_its_children_and_grows() {
    let card =
        node(r#"{ kind = "card", border = "plain", padding = { 1, 2 }, children = { "ab" } }"#);
    assert_eq!(render::preferred_height(&card, 10), 5);
    let buffer = paint_node(card, 10, 5);
    assert_eq!(
        rows(&buffer),
        vec![
            "┌────────┐",
            "│        │",
            "│  ab    │",
            "│        │",
            "└────────┘"
        ]
    );
    let card = node(
        r#"{ kind = "card", border = "none", padding = { 0, 1, 0, 3 }, children = { "ab" } }"#,
    );
    assert_eq!(rows(&paint_node(card, 8, 1)), vec!["   ab"]);
}

#[test]
fn a_borderless_card_draws_its_title_row_and_now_its_footer_row() {
    let card = node(
        r#"{ kind = "card", border = "none", title = "head", footer = "foot",
             children = { "body" } }"#,
    );
    assert_eq!(render::preferred_height(&card, 10), 3);
    assert_eq!(rows(&paint_node(card, 10, 3)), vec!["head", "body", "foot"]);
}

#[test]
fn a_horizontal_card_lays_its_children_over_the_whole_width() {
    let card =
        node(r#"{ kind = "card", border = "horizontal", title = "t", children = { "abcdef" } }"#);
    assert_eq!(render::preferred_height(&card, 6), 3);
    assert_eq!(
        rows(&paint_node(card, 6, 3)),
        vec!["t─────", "abcdef", "──────"]
    );
}

#[test]
fn card_fields_reject_wrong_values_by_name() {
    for (source, needle) in [
        (r#"{ kind = "card", title_pos = "middle" }"#, "title_pos"),
        (r#"{ kind = "card", footer_pos = 3 }"#, "footer_pos"),
        (r#"{ kind = "card", padding = 9 }"#, "padding"),
        (r#"{ kind = "card", padding = { 1, 2, 3 } }"#, "padding"),
        (r#"{ kind = "card", padding = "1" }"#, "padding"),
        (r#"{ kind = "card", padding = { 1, -1 } }"#, "padding"),
    ] {
        let error = try_node(source).unwrap_err().to_string();
        assert!(error.contains(needle), "{source}: {error}");
    }
    let RenderNode::Card(card) = node(r#"{ kind = "card", padding = 2 }"#) else {
        panic!("a card");
    };
    assert_eq!(
        card.padding,
        Padding {
            top: 2,
            right: 2,
            bottom: 2,
            left: 2
        }
    );
    let RenderNode::Card(card) = node(r#"{ kind = "card", padding = { 1, 2, 3, 4 } }"#) else {
        panic!("a card");
    };
    assert_eq!(
        card.padding,
        Padding {
            top: 1,
            right: 2,
            bottom: 3,
            left: 4
        }
    );
}

// ---- line.fill ------------------------------------------------------------

#[test]
fn a_line_fill_makes_a_rule_around_its_label() {
    let rule = |align: &str| {
        rows(&paint_node(
            node(&format!(
                r#"{{ kind = "line", fill = "─", align = "{align}", spans = {{ " ctx " }} }}"#
            )),
            12,
            1,
        ))[0]
            .clone()
    };
    assert_eq!(rule("left"), " ctx ───────");
    assert_eq!(rule("center"), "─── ctx ────");
    assert_eq!(rule("right"), "─────── ctx");
    // No spans: a plain rule. The fill takes the line's style.
    let buffer = paint_node(
        node(r#"{ kind = "line", fill = "=", style = "hot", spans = {} }"#),
        4,
        1,
    );
    assert_eq!(rows(&buffer)[0], "====");
    assert_eq!(buffer[(0, 0)].fg, Color::Rgb(255, 0, 0));
}

#[test]
fn a_line_fill_must_be_one_cell() {
    for fill in [r#""""#, r#""ab""#, r#""\u{4f60}""#, r#""\t""#, "3"] {
        let error = try_node(&format!(
            r#"{{ kind = "line", fill = {fill}, spans = {{}} }}"#
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("fill"), "{fill}: {error}");
    }
}

// ---- id -------------------------------------------------------------------

#[test]
fn any_node_carries_an_id_and_painting_ignores_it() {
    for kind in [
        r#"kind = "text", text = "a""#,
        r#"kind = "line", spans = { "a" }"#,
        r#"kind = "vstack", children = {}"#,
        r#"kind = "hstack", children = {}"#,
        r#"kind = "card""#,
        r#"kind = "gauge", ratio = 0.5"#,
        r#"kind = "spacer""#,
        r#"kind = "list", items = {}"#,
        r#"kind = "json", value = 1"#,
        r#"kind = "table", rows = {}"#,
        r#"kind = "link", text = "a", url = "https://x.test""#,
        r#"kind = "tree", label = "a""#,
        r#"kind = "float", child = "a""#,
    ] {
        let tagged = node(&format!(r#"{{ {kind}, id = "row-1" }}"#));
        assert_eq!(tagged.id(), Some("row-1"), "{kind}");
        let plain = node(&format!("{{ {kind} }}"));
        assert_eq!(plain.id(), None);
        assert_eq!(
            rows(&paint_node(tagged.clone(), 6, 2)),
            rows(&paint_node(plain, 6, 2)),
            "{kind}"
        );
        // It survives the JSON round trip renderers go through.
        let back: RenderNode =
            serde_json::from_str(&serde_json::to_string(&tagged).unwrap()).unwrap();
        assert_eq!(back, tagged);
    }
    // Spans and tree children carry theirs too.
    let RenderNode::Line(l) = node(r#"{ kind = "line", spans = { { text = "a", id = "s" } } }"#)
    else {
        panic!("a line");
    };
    assert_eq!(l.spans[0].id.as_deref(), Some("s"));
    let RenderNode::Tree(t) =
        node(r#"{ kind = "tree", label = "a", children = { { label = "b", id = "kid" } } }"#)
    else {
        panic!("a tree");
    };
    assert_eq!(t.children[0].id.as_deref(), Some("kid"));
}

#[test]
fn a_bad_id_is_an_error_naming_it() {
    for id in [
        "1",
        r#""""#,
        &format!("{:?}", "x".repeat(65)),
        r#""a\nb""#,
        "{}",
    ] {
        let error = try_node(&format!(r#"{{ kind = "text", text = "a", id = {id} }}"#))
            .unwrap_err()
            .to_string();
        assert!(error.contains("`id`"), "{id}: {error}");
    }
}

#[test]
fn an_id_counts_toward_the_text_budget() {
    let node = node(r#"{ kind = "text", text = "ab", id = "0123456789" }"#);
    let budget = RenderBudget {
        max_text_bytes: 11,
        ..RenderBudget::default()
    };
    assert!(validate_render_tree(&node, &budget).is_err());
}

// ---- the frame geometry the window layer gets -----------------------------

pub(super) fn approval_item() -> rb_ipc::BatchApprovalItem {
    rb_ipc::BatchApprovalItem {
        tool_use_id: None,
        grants: None,
        cwd: None,
        approval_id: "ap-1".into(),
        tool_name: "shell".into(),
        args: serde_json::json!({ "cmd": "ls" }),
        reason: "needs approval".into(),
        mode: "regular".into(),
        matched_rules: vec![],
        has_preview: false,
        preview: None,
        choices: Vec::new(),
        editable: None,
        served: false,
        auto_review: None,
    }
}

/// The panel rects of the last frame, as the window layer gets them.
fn drawn(runtime: &TuiRuntime) -> Vec<(String, Rect)> {
    runtime
        .render_cache
        .areas
        .iter()
        .map(|(id, rect)| (id.clone(), *rect))
        .collect()
}

#[tokio::test]
async fn the_input_cursor_is_the_cell_the_input_panel_drew_it_in() {
    let (_dir, mut runtime, _rx) = super::tests::make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "hello".into();
    runtime.surface.input.cursor = 5;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 12)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();
    let panels = drawn(&runtime);
    let cursor = runtime.input_cursor(&panels).expect("a cursor");
    let input = super::draw::drawn_panels(&panels)["input"];
    assert!(input.contains(cursor), "{cursor:?} in {input:?}");
    // The cell the terminal cursor was put in.
    assert_eq!(
        terminal.get_cursor_position().unwrap(),
        ratatui::layout::Position::new(cursor.x, cursor.y)
    );
    // An input with no rect this frame has no cursor.
    let gone: Vec<(String, Rect)> = panels
        .iter()
        .map(|(id, rect)| {
            let rect = if id == "input" {
                Rect::new(rect.x, rect.y, 0, 0)
            } else {
                *rect
            };
            (id.clone(), rect)
        })
        .collect();
    assert_eq!(runtime.input_cursor(&gone), None);
}

#[tokio::test]
async fn while_an_approval_is_up_windows_avoid_the_card_and_the_transcript() {
    let (_dir, mut runtime, _rx) = super::tests::make_runtime().await;
    runtime
        .handle_server_event(rb_ipc::ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![approval_item()],
            held_allow: vec![],
        })
        .await
        .unwrap();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();
    let panels = drawn(&runtime);
    let map = super::draw::drawn_panels(&panels);
    assert!(map.values().all(|rect| !rect.is_empty()));
    let input = map["input"];
    let avoid = super::draw::window_avoid(&panels, true).expect("an approval rect");
    assert_eq!(avoid.intersection(input), input);
    let transcript = map["transcript"];
    assert_eq!(avoid.intersection(transcript), transcript);
    assert_eq!(super::draw::window_avoid(&panels, false), None);
}

#[test]
fn keeping_rect_puts_the_approval_cells_back_after_the_window_layer() {
    let buffer = draw(6, 3, |frame| {
        frame.render_widget(
            ratatui::widgets::Paragraph::new("card")
                .style(ratatui::style::Style::default().fg(Color::Red)),
            Rect::new(0, 2, 6, 1),
        );
        super::draw::keeping_rect(frame, Some(Rect::new(0, 2, 6, 1)), |frame| {
            frame.render_widget(ratatui::widgets::Clear, frame.area());
            frame.render_widget(
                ratatui::widgets::Paragraph::new("win\nwin\nwin"),
                frame.area(),
            );
        });
        // No rect, or one off the screen: just draws.
        super::draw::keeping_rect(frame, None, |frame| {
            frame.render_widget(ratatui::widgets::Paragraph::new("w"), Rect::new(5, 0, 1, 1));
        });
        super::draw::keeping_rect(frame, Some(Rect::new(50, 50, 3, 3)), |_| {});
    });
    assert_eq!(rows(&buffer), vec!["win  w", "win", "card"]);
    assert_eq!(buffer[(0, 2)].fg, Color::Red);
}

#[test]
fn a_borderless_card_leaves_the_style_under_it() {
    // It sets no fill, so the pass over its area is skipped and the cells
    // keep what was painted before.
    let card = node(r#"{ kind = "card", border = "none", children = { "" } }"#);
    let themes = themes();
    let buffer = colored(8, 2, |frame| {
        render_node_into_styled(card, frame, frame.area(), &themes)
    });
    assert_eq!(buffer[(5, 1)].bg, Color::Rgb(100, 100, 100));
    assert_eq!(buffer[(5, 1)].fg, Color::Rgb(200, 100, 0));
}

#[test]
fn a_node_is_read_from_its_own_fields_not_its_metatable() {
    // Nodes are read raw: a field a metatable's `__index` would supply is
    // not there, so a kit `Line` costs no method lookups to convert.
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua
        .load(
            r#"local base = { kind = "text", text = "inherited" }
               local n = setmetatable({}, { __index = base })
               local line = setmetatable({ kind = "line", spans = { "own" } }, { __index = { fill = "-" } })
               return { n, line }"#,
        )
        .eval()
        .unwrap();
    let mlua::Value::Table(list) = value else {
        panic!("a table")
    };
    let inherited: mlua::Value = list.get(1).unwrap();
    let text = render_node_from_lua_value(inherited)
        .map(|node| format!("{node:?}"))
        .unwrap_or_default();
    assert!(!text.contains("inherited"), "{text}");
    let own: mlua::Value = list.get(2).unwrap();
    let RenderNode::Line(line) = render_node_from_lua_value(own).unwrap() else {
        panic!("a line")
    };
    assert_eq!(line.fill, None, "the metatable's fill is not read");
}
