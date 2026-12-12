use super::*;
use ratatui::layout::Rect;
use ratatui::style::Style;

const DEFAULTS: Defaults = Defaults {
    fg: Color::Rgb(0xee, 0xee, 0xee),
    bg: Color::Rgb(0x11, 0x11, 0x11),
};

fn buffer(width: u16, height: u16) -> Buffer {
    Buffer::empty(Rect::new(0, 0, width, height))
}

fn put(buffer: &mut Buffer, x: u16, y: u16, text: &str, style: Style) {
    buffer.set_string(x, y, text, style);
}

#[test]
fn a_small_frame_draws_as_the_golden_picture() {
    let mut b = buffer(4, 2);
    put(&mut b, 0, 0, "╭─", Style::new().fg(Color::Red));
    put(
        &mut b,
        2,
        0,
        "a",
        Style::new()
            .fg(Color::Rgb(1, 2, 3))
            .bg(Color::Indexed(21))
            .add_modifier(Modifier::BOLD),
    );
    put(
        &mut b,
        0,
        1,
        "<b",
        Style::new()
            .fg(Color::Indexed(196))
            .add_modifier(Modifier::REVERSED | Modifier::ITALIC),
    );
    put(&mut b, 3, 1, "▄", Style::new().fg(Color::Green));
    let cursor = UiCursor {
        x: 2,
        y: 1,
        shape: Some("bar".into()),
    };
    let got = svg(&b, Some(&cursor), DEFAULTS);
    assert_eq!(got, include_str!("golden.svg"));
}

/// The glyphs of each text run, each glyph with its `x`.
fn runs(svg: &str) -> Vec<Vec<(String, String)>> {
    svg.split("<text ")
        .skip(1)
        .map(|run| {
            let run = &run[..run.find("</text>").unwrap()];
            run.split("<tspan x=\"")
                .skip(1)
                .map(|span| {
                    let (x, rest) = span.split_once("\">").unwrap();
                    (x.to_string(), rest.trim_end_matches("</tspan>").to_string())
                })
                .collect()
        })
        .collect()
}

/// The `x` of each glyph of the text run that holds `glyphs`.
fn xs_of(svg: &str, glyphs: &str) -> String {
    runs(svg)
        .into_iter()
        .find(|run| run.iter().map(|(_, g)| g.as_str()).collect::<String>() == glyphs)
        .expect(glyphs)
        .into_iter()
        .map(|(x, _)| x)
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn a_wide_character_takes_two_cells_and_the_next_one_lines_up() {
    let mut b = buffer(6, 1);
    put(&mut b, 0, 0, "a界b✓c", Style::new().bg(Color::Blue));
    let got = svg(&b, None, DEFAULTS);
    // `界` takes cells 1 and 2: `b` is in cell 3, at 3 cell widths.
    assert_eq!(xs_of(&got, "a界b✓c"), "0 9 27 36 45");
    // One tint covers the run, the wide character's second cell included.
    assert!(got.contains(r##"<rect x="0" y="0" width="54" height="19" fill="#2472c8"/>"##));
}

#[test]
fn box_drawing_is_lines_that_meet_at_the_cell_edges() {
    let mut b = buffer(3, 3);
    for (y, row) in ["┌─┐", "│ │", "└─┘"].iter().enumerate() {
        put(&mut b, 0, y as u16, row, Style::new());
    }
    let got = svg(&b, None, DEFAULTS);
    assert!(!got.contains("<text"), "no border is text: {got}");
    // The horizontal arms of the top row reach x = 9 and x = 18, where the
    // next cell's arms start: the line is unbroken.
    for edge in [r#"x2="9" y2="9.5""#, r#"x2="18" y2="9.5""#] {
        assert!(got.contains(edge), "{edge}: {got}");
    }
    // The left border runs from the top row's centre to the bottom row's
    // through the middle row's full height.
    assert!(
        got.contains(r#"<line x1="4.5" y1="29" x2="4.5" y2="19""#),
        "{got}"
    );
    assert!(
        got.contains(r#"<line x1="4.5" y1="28" x2="4.5" y2="38""#),
        "{got}"
    );
}

#[test]
fn reset_takes_the_terminal_colors_the_defaults_give() {
    let mut b = buffer(2, 1);
    put(&mut b, 0, 0, "x", Style::new());
    let light = Defaults {
        fg: Color::Rgb(0x1f, 0x23, 0x28),
        bg: Color::Rgb(0xff, 0xff, 0xff),
    };
    let got = svg(&b, None, light);
    assert!(got.contains(r##"<rect width="18" height="19" fill="#ffffff"/>"##));
    assert!(
        got.contains(r##"fill="#1f2328"><tspan x="0">x</tspan></text>"##),
        "{got}"
    );
}

/// A theme switch changes the picture's colors to the theme's.
#[tokio::test]
async fn the_picture_takes_the_active_themes_colors() {
    let dir = tempfile::tempdir().unwrap();
    let plugins = crate::lua::test_support::sources(dir.path()).bundled();
    let mut ui = crate::runtime::HeadlessUi::new(
        plugins,
        crate::lua::test_support::bundle(),
        dir.path().to_path_buf(),
        (40, 10),
    )
    .unwrap();
    ui.start().await.unwrap();
    async fn page(ui: &mut crate::runtime::HeadlessUi, theme: &str) -> String {
        ui.eval(&format!("rb.ui.theme.set_theme('{theme}') return true"))
            .await
            .unwrap();
        let svg = ui.snapshot_svg().unwrap();
        let start = svg
            .find(r#"<rect width="360" height="190" fill=""#)
            .unwrap()
            + 37;
        svg[start..start + 7].to_string()
    }
    assert_eq!(page(&mut ui, "github-light").await, "#ffffff");
    assert_eq!(page(&mut ui, "github-dark").await, "#0d1117");
}
