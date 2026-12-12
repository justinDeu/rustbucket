//! A frame as an SVG picture, for `rustbucket ui-inspect do snapshot`:
//! what a terminal would show, cell for cell, to attach to a merge request.
//!
//! Every cell sits on a fixed grid, so nothing depends on the viewer's font
//! metrics: backgrounds are one rectangle per run of a row, edge to edge;
//! text is placed character by character; box drawing and block elements are
//! drawn as lines and rectangles that meet their neighbours, so borders join
//! and rows have no gaps between them.

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use rb_ipc::ui_inspection::UiCursor;
use std::fmt::Write as _;
use unicode_width::UnicodeWidthStr;

/// Cell width and height in pixels.
const CELL_W: f32 = 9.0;
const CELL_H: f32 = 19.0;
/// From the top of a cell to the text's baseline.
const BASELINE: f32 = 14.0;
const FONT_SIZE: f32 = 15.0;
const FONT: &str = "'JetBrains Mono', 'Fira Code', 'FiraCode Nerd Font Mono', 'DejaVu Sans Mono', \
                    Menlo, Consolas, 'Liberation Mono', monospace";

/// What `Reset` stands for: the terminal's own colors, which a theme's
/// palette `fg` and `bg` say.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Defaults {
    pub fg: Color,
    pub bg: Color,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            fg: Color::Rgb(0xd4, 0xd4, 0xd4),
            bg: Color::Rgb(0x1e, 0x1e, 0x1e),
        }
    }
}

/// The xterm colors of the 16 named ones, as most terminals ship them.
const ANSI: [(u8, u8, u8); 16] = [
    (0x00, 0x00, 0x00),
    (0xcd, 0x31, 0x31),
    (0x0d, 0xbc, 0x79),
    (0xe5, 0xe5, 0x10),
    (0x24, 0x72, 0xc8),
    (0xbc, 0x3f, 0xbc),
    (0x11, 0xa8, 0xcd),
    (0xe5, 0xe5, 0xe5),
    (0x66, 0x66, 0x66),
    (0xf1, 0x4c, 0x4c),
    (0x23, 0xd1, 0x8b),
    (0xf5, 0xf5, 0x43),
    (0x3b, 0x8e, 0xea),
    (0xd6, 0x70, 0xd6),
    (0x29, 0xb8, 0xdb),
    (0xff, 0xff, 0xff),
];

fn rgb(color: Color, reset: Color) -> (u8, u8, u8) {
    let index = match color {
        Color::Reset => return rgb(reset, Color::Rgb(0, 0, 0)),
        Color::Rgb(r, g, b) => return (r, g, b),
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
        Color::Indexed(n) => n,
    };
    match index {
        0..=15 => ANSI[usize::from(index)],
        16..=231 => {
            let n = index - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (level(n / 36), level((n / 6) % 6), level(n % 6))
        }
        _ => {
            let v = 8 + (index - 232) * 10;
            (v, v, v)
        }
    }
}

fn hex((r, g, b): (u8, u8, u8)) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// A cell's colors as drawn: `Reset` resolved, reverse applied.
fn colors(fg: Color, bg: Color, modifier: Modifier, defaults: Defaults) -> (String, String) {
    let fg = hex(rgb(fg, defaults.fg));
    let bg = hex(rgb(bg, defaults.bg));
    if modifier.contains(Modifier::REVERSED) {
        (bg, fg)
    } else {
        (fg, bg)
    }
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// The strokes of a box drawing character: up, right, down, left, each
/// 0 (none), 1 (light), 2 (heavy) or 3 (double); `true` for a rounded
/// corner.
fn box_strokes(c: char) -> Option<([u8; 4], bool)> {
    let s = |u, r, d, l| Some(([u, r, d, l], false));
    match c {
        '─' | '┄' | '┈' | '╌' => s(0, 1, 0, 1),
        '━' | '┅' | '┉' | '╍' => s(0, 2, 0, 2),
        '│' | '┆' | '┊' | '╎' => s(1, 0, 1, 0),
        '┃' | '┇' | '┋' | '╏' => s(2, 0, 2, 0),
        '┌' => s(0, 1, 1, 0),
        '┐' => s(0, 0, 1, 1),
        '└' => s(1, 1, 0, 0),
        '┘' => s(1, 0, 0, 1),
        '├' => s(1, 1, 1, 0),
        '┤' => s(1, 0, 1, 1),
        '┬' => s(0, 1, 1, 1),
        '┴' => s(1, 1, 0, 1),
        '┼' => s(1, 1, 1, 1),
        '┏' => s(0, 2, 2, 0),
        '┓' => s(0, 0, 2, 2),
        '┗' => s(2, 2, 0, 0),
        '┛' => s(2, 0, 0, 2),
        '┣' => s(2, 2, 2, 0),
        '┫' => s(2, 0, 2, 2),
        '┳' => s(0, 2, 2, 2),
        '┻' => s(2, 2, 0, 2),
        '╋' => s(2, 2, 2, 2),
        '═' => s(0, 3, 0, 3),
        '║' => s(3, 0, 3, 0),
        '╔' => s(0, 3, 3, 0),
        '╗' => s(0, 0, 3, 3),
        '╚' => s(3, 3, 0, 0),
        '╝' => s(3, 0, 0, 3),
        '╠' => s(3, 3, 3, 0),
        '╣' => s(3, 0, 3, 3),
        '╦' => s(0, 3, 3, 3),
        '╩' => s(3, 3, 0, 3),
        '╬' => s(3, 3, 3, 3),
        '╴' => s(0, 0, 0, 1),
        '╵' => s(1, 0, 0, 0),
        '╶' => s(0, 1, 0, 0),
        '╷' => s(0, 0, 1, 0),
        '╭' => Some(([0, 1, 1, 0], true)),
        '╮' => Some(([0, 0, 1, 1], true)),
        '╯' => Some(([1, 0, 0, 1], true)),
        '╰' => Some(([1, 1, 0, 0], true)),
        _ => None,
    }
}

/// The part of the cell a block element fills: x, y, width, height as
/// fractions of the cell, and the opacity of a shade.
fn block_fill(c: char) -> Option<(f32, f32, f32, f32, f32)> {
    let eighth = |n: u32| n as f32 / 8.0;
    Some(match c {
        '█' => (0.0, 0.0, 1.0, 1.0, 1.0),
        '▀' => (0.0, 0.0, 1.0, 0.5, 1.0),
        '▔' => (0.0, 0.0, 1.0, eighth(1), 1.0),
        '▕' => (1.0 - eighth(1), 0.0, eighth(1), 1.0, 1.0),
        '▐' => (0.5, 0.0, 0.5, 1.0, 1.0),
        '░' => (0.0, 0.0, 1.0, 1.0, 0.25),
        '▒' => (0.0, 0.0, 1.0, 1.0, 0.5),
        '▓' => (0.0, 0.0, 1.0, 1.0, 0.75),
        '▁'..='▇' => {
            let n = c as u32 - '▁' as u32 + 1;
            (0.0, 1.0 - eighth(n), 1.0, eighth(n), 1.0)
        }
        '▉'..='▏' => {
            let n = 8 - (c as u32 - '▉' as u32 + 1);
            (0.0, 0.0, eighth(n), 1.0, 1.0)
        }
        _ => return None,
    })
}

fn draw_box(out: &mut String, x: f32, y: f32, color: &str, strokes: [u8; 4], rounded: bool) {
    let (cx, cy) = (x + CELL_W / 2.0, y + CELL_H / 2.0);
    if rounded {
        // The two arms of the corner meet in a quarter curve.
        let r = CELL_W / 2.0;
        let (ex, ey) = if strokes[1] > 0 {
            (x + CELL_W, cy)
        } else {
            (x, cy)
        };
        let vy = if strokes[0] > 0 { y } else { y + CELL_H };
        let sx = if ex > cx { cx + r } else { cx - r };
        let sy = if vy > cy { cy + r } else { cy - r };
        let _ = write!(
            out,
            r#"<path d="M{ex} {ey}H{sx}Q{cx} {cy} {cx} {sy}V{vy}" fill="none" stroke="{color}" stroke-width="1"/>"#
        );
        return;
    }
    // Each arm runs from past the centre to the cell's edge, so arms of
    // one cell meet and arms of neighbouring cells touch.
    let ends = [(cx, y), (x + CELL_W, cy), (cx, y + CELL_H), (x, cy)];
    for (arm, kind) in strokes.iter().enumerate() {
        let (ex, ey) = ends[arm];
        let vertical = arm % 2 == 0;
        let offsets: &[f32] = match kind {
            0 => continue,
            3 => &[-1.5, 1.5],
            _ => &[0.0],
        };
        let width = if *kind == 2 { 2.0 } else { 1.0 };
        for offset in offsets {
            let (x1, y1, x2, y2) = if vertical {
                let back = if ey < cy {
                    cy + width / 2.0
                } else {
                    cy - width / 2.0
                };
                (cx + offset, back, ex + offset, ey)
            } else {
                let back = if ex < cx {
                    cx + width / 2.0
                } else {
                    cx - width / 2.0
                };
                (back, cy + offset, ex, ey + offset)
            };
            let _ = write!(
                out,
                r#"<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{color}" stroke-width="{width}"/>"#
            );
        }
    }
}

/// The text style of a run: every cell of a run shares it.
#[derive(Clone, PartialEq)]
struct TextStyle {
    fill: String,
    bold: bool,
    italic: bool,
    dim: bool,
    underline: bool,
    crossed: bool,
}

/// Open a run's `<text>`. Each glyph then goes in a `<tspan>` with its own
/// `x`: librsvg (`rsvg-convert`) places only the first of an `x` list and
/// lets the rest follow the font's advance, which drifts off the grid.
fn open_text(out: &mut String, style: &TextStyle, y: f32) {
    let _ = write!(out, r#"<text y="{y}" fill="{}""#, style.fill);
    if style.bold {
        out.push_str(r#" font-weight="bold""#);
    }
    if style.italic {
        out.push_str(r#" font-style="italic""#);
    }
    if style.dim {
        out.push_str(r#" fill-opacity="0.6""#);
    }
    match (style.underline, style.crossed) {
        (true, true) => out.push_str(r#" text-decoration="underline line-through""#),
        (true, false) => out.push_str(r#" text-decoration="underline""#),
        (false, true) => out.push_str(r#" text-decoration="line-through""#),
        (false, false) => {}
    }
    out.push('>');
}

/// The picture of `buffer`, with the cursor where the frame put it.
pub(crate) fn svg(buffer: &Buffer, cursor: Option<&UiCursor>, defaults: Defaults) -> String {
    let area = buffer.area;
    let (width, height) = (area.width, area.height);
    let (pw, ph) = (f32::from(width) * CELL_W, f32::from(height) * CELL_H);
    let base_bg = hex(rgb(defaults.bg, Color::Rgb(0, 0, 0)));
    let mut out = String::new();
    let _ = write!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{pw}" height="{ph}" viewBox="0 0 {pw} {ph}" font-family="{FONT}" font-size="{FONT_SIZE}" style="font-variant-ligatures:none" xml:space="preserve">"#
    );
    let _ = write!(
        out,
        r#"<rect width="{pw}" height="{ph}" fill="{base_bg}"/><g shape-rendering="crispEdges">"#
    );
    // What each cell draws: its colors, and the cell that carries its glyph
    // (the second half of a wide character takes the first half's).
    let mut cells = Vec::with_capacity(usize::from(width) * usize::from(height));
    for y in 0..height {
        let mut owner: Option<(u16, usize)> = None;
        for x in 0..width {
            let cell = &buffer[(x, y)];
            let (src_x, cell) = match owner {
                Some((ox, left)) if left > 0 => {
                    owner = Some((ox, left - 1));
                    (ox, &buffer[(ox, y)])
                }
                _ => {
                    let w = cell.symbol().width();
                    owner = (w > 1).then_some((x, w - 1));
                    (x, cell)
                }
            };
            let (fg, bg) = colors(cell.fg, cell.bg, cell.modifier, defaults);
            cells.push((src_x, fg, bg, cell.modifier));
        }
    }
    // Backgrounds: one rectangle per run of a row whose color is not the
    // page's.
    for y in 0..height {
        let row = &cells[usize::from(y) * usize::from(width)..][..usize::from(width)];
        let mut x = 0;
        while x < row.len() {
            let bg = &row[x].2;
            let start = x;
            while x < row.len() && &row[x].2 == bg {
                x += 1;
            }
            if *bg != base_bg {
                let _ = write!(
                    out,
                    r#"<rect x="{}" y="{}" width="{}" height="{CELL_H}" fill="{bg}"/>"#,
                    start as f32 * CELL_W,
                    f32::from(y) * CELL_H,
                    (x - start) as f32 * CELL_W,
                );
            }
        }
    }
    // Box drawing and blocks, then text.
    let mut text = String::new();
    for y in 0..height {
        let top = f32::from(y) * CELL_H;
        let mut run: Option<(TextStyle, Vec<(f32, &str)>)> = None;
        let flush = |text: &mut String, run: &mut Option<(TextStyle, Vec<(f32, &str)>)>| {
            if let Some((style, glyphs)) = run.take() {
                open_text(text, &style, top + BASELINE);
                for (x, glyph) in glyphs {
                    let _ = write!(text, r#"<tspan x="{x}">{}</tspan>"#, escape(glyph));
                }
                text.push_str("</text>");
            }
        };
        for x in 0..width {
            let index = usize::from(y) * usize::from(width) + usize::from(x);
            let (src_x, fg, _, modifier) = &cells[index];
            let left = f32::from(x) * CELL_W;
            let symbol = buffer[(x, y)].symbol();
            let first = symbol.chars().next();
            // The second half of a wide character: its glyph is drawn, and
            // the run goes on past it.
            if *src_x != x {
                continue;
            }
            let glyph = !modifier.contains(Modifier::HIDDEN) && !symbol.trim().is_empty();
            if !glyph {
                flush(&mut text, &mut run);
                continue;
            }
            if let Some((strokes, rounded)) = first.and_then(box_strokes) {
                flush(&mut text, &mut run);
                draw_box(&mut out, left, top, fg, strokes, rounded);
                continue;
            }
            if let Some((fx, fy, fw, fh, opacity)) = first.and_then(block_fill) {
                flush(&mut text, &mut run);
                let _ = write!(
                    out,
                    r#"<rect x="{}" y="{}" width="{}" height="{}" fill="{fg}" fill-opacity="{opacity}"/>"#,
                    left + fx * CELL_W,
                    top + fy * CELL_H,
                    fw * CELL_W,
                    fh * CELL_H,
                );
                continue;
            }
            let style = TextStyle {
                fill: fg.clone(),
                bold: modifier.contains(Modifier::BOLD),
                italic: modifier.contains(Modifier::ITALIC),
                dim: modifier.contains(Modifier::DIM),
                underline: modifier.contains(Modifier::UNDERLINED),
                crossed: modifier.contains(Modifier::CROSSED_OUT),
            };
            if run.as_ref().is_some_and(|(s, _)| *s != style) {
                flush(&mut text, &mut run);
            }
            let (_, glyphs) = run.get_or_insert_with(|| (style, Vec::new()));
            // A cluster of several characters (an emoji with its modifier)
            // goes out as one glyph.
            glyphs.push((left, symbol));
        }
        flush(&mut text, &mut run);
    }
    out.push_str("</g>");
    out.push_str(&text);
    if let Some(cursor) = cursor.filter(|c| c.x < width && c.y < height) {
        let index = usize::from(cursor.y) * usize::from(width) + usize::from(cursor.x);
        let fg = &cells[index].1;
        let (x, y) = (f32::from(cursor.x) * CELL_W, f32::from(cursor.y) * CELL_H);
        let (cx, cy, cw, ch, opacity) = match cursor.shape.as_deref() {
            Some("bar") => (x, y, 2.0, CELL_H, 1.0),
            Some("underline") => (x, y + CELL_H - 2.0, CELL_W, 2.0, 1.0),
            _ => (x, y, CELL_W, CELL_H, 0.5),
        };
        let _ = write!(
            out,
            r#"<rect x="{cx}" y="{cy}" width="{cw}" height="{ch}" fill="{fg}" fill-opacity="{opacity}"/>"#
        );
    }
    out.push_str("</svg>\n");
    out
}

#[cfg(test)]
mod tests;
