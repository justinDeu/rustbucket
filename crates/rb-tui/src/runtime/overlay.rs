//! The shared look of the floating overlays: the pickers, help and jobs.
//!
//! Every color comes from the theme, as `overlay.*` styles (plus `status.*`
//! for state), so a theme restyles all of them at once. Each overlay is a
//! centered rounded box with the title in its top border, one row of key
//! hints at the bottom, and a column of padding inside the border.

use ratatui::Frame;
use ratatui::layout::{Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::TuiRuntime;
use crate::theme::ThemeRegistry;
use crate::win_geometry::{Padding, WinBorder, WinRects, chrome_rects};

/// The theme styles an overlay draws with: the `ui.picker.*` groups of the
/// picker surface, plus the generic state groups (`ui.key`, `status.*`) the
/// pickers share with everything else.
#[derive(Clone, Copy)]
pub(super) struct OverlayStyles {
    pub border: Style,
    pub background: Style,
    pub query: Style,
    /// The query line's prefix and its box.
    pub prompt: Style,
    pub title: Style,
    pub item: Style,
    pub dim: Style,
    /// The selected row: `ui.picker.item.selected`.
    pub selected: Style,
    /// A section heading over a run of rows.
    pub section: Style,
    /// The key-hint footer's text (its keys draw in `ui.key`).
    pub hint: Style,
    /// The entry that is the current one of the session (the model in use,
    /// the registered provider).
    pub current: Style,
    /// A column with no style of its own, named by position through
    /// `ui.picker.col.<name>`, resolves before these fall back to the row.
    pub matched: Style,
    pub scrollbar: Style,
    pub scrollbar_thumb: Style,
    pub key: Style,
    pub warn: Style,
    pub err: Style,
}

impl OverlayStyles {
    pub fn resolve(themes: &ThemeRegistry) -> Self {
        Self {
            border: themes.to_ratatui_style("ui.picker.border"),
            background: Style::default(),
            query: themes.to_ratatui_style("ui.picker.query"),
            prompt: themes.to_ratatui_style("ui.picker.prompt"),
            title: themes.to_ratatui_style("ui.picker.title"),
            item: themes.to_ratatui_style("ui.picker.item"),
            dim: themes.to_ratatui_style("ui.picker.dim"),
            selected: themes.to_ratatui_style("ui.picker.item.selected"),
            section: themes.to_ratatui_style("ui.picker.section"),
            hint: themes.to_ratatui_style("ui.picker.hint"),
            current: themes.to_ratatui_style("ui.picker.current"),
            matched: themes.to_ratatui_style("ui.picker.match"),
            scrollbar: themes.to_ratatui_style("ui.picker.scrollbar"),
            scrollbar_thumb: themes.to_ratatui_style("ui.picker.scrollbar.thumb"),
            key: themes.to_ratatui_style("ui.key"),
            warn: themes.to_ratatui_style("status.warn"),
            err: themes.to_ratatui_style("status.err"),
        }
    }
}

// ---------------------------------------------------------------------------
// Chrome: the one border, title and footer painter
// ---------------------------------------------------------------------------

/// What a window dims or restyles under itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Backdrop {
    None,
    /// Blend toward the backdrop style's background by this percent, 1..100.
    Dim(u8),
    /// Lay this theme style over every cell.
    Style(String),
}

pub(crate) struct WinChrome<'a> {
    pub border: &'a WinBorder,
    pub title: Option<&'a crate::render_tree::LineNode>,
    pub title_pos: crate::render_tree::LineAlign,
    pub footer: Option<&'a crate::render_tree::LineNode>,
    pub footer_pos: crate::render_tree::LineAlign,
    /// Theme style names: normal, border, title, footer.
    pub normal: &'a str,
    pub border_style: &'a str,
    pub title_style: &'a str,
    pub footer_style: &'a str,
    pub focused: bool,
    /// `border_style` with `ui.border.focus` over it, when the caller keeps
    /// it; else it is built when focused.
    pub focus_border: Option<&'a str>,
    /// The title and footer already carry the cell of room an edge label
    /// takes (`edge_label`).
    pub padded: bool,
}

/// The style a focused window adds to its border, when the theme has it.
pub(crate) const FOCUSED_BORDER_STYLE: &str = "ui.border.focus";

/// Clear `rects.outer`, fill it with `normal`, draw border, title and footer.
pub(crate) fn paint_window(
    frame: &mut Frame,
    rects: &WinRects,
    chrome: &WinChrome,
    themes: &ThemeRegistry,
) {
    let outer = rects.outer.intersection(frame.area());
    if outer.is_empty() {
        return;
    }
    let under = BorderUnder::of(frame.buffer_mut(), rects.outer);
    frame.render_widget(Clear, outer);
    let normal = themes.to_ratatui_style(chrome.normal);
    let border = if chrome.focused {
        match chrome.focus_border {
            Some(name) => themes.to_ratatui_style(name),
            None => themes.to_ratatui_style(&focused_border(chrome.border_style)),
        }
    } else {
        themes.to_ratatui_style(chrome.border_style)
    };
    let edges = chrome.border.edges();
    record_chrome(
        rects,
        chrome,
        edges.top,
        edges.bottom,
        edges.left,
        edges.right,
    );
    // A title on a border row reads ` title `; on a row of its own, as given.
    let label = |line: Option<&crate::render_tree::LineNode>, pos, style: &str, on_edge: bool| {
        line.filter(|l| l.spans.iter().any(|s| !s.text.is_empty()))
            .map(|line| ChromeLabel {
                line: if on_edge && !chrome.padded {
                    padded(line)
                } else {
                    line.clone()
                },
                pos,
                style: themes.to_ratatui_style(style),
                ellipsis: true,
            })
    };
    paint_chrome(
        frame.buffer_mut(),
        rects,
        chrome.border,
        normal,
        border,
        &under,
        label(
            chrome.title,
            chrome.title_pos,
            chrome.title_style,
            edges.top,
        ),
        label(
            chrome.footer,
            chrome.footer_pos,
            chrome.footer_style,
            edges.bottom,
        ),
        themes,
    );
}

/// The border style of a focused window: `ui.border.focus` over `border`.
pub(crate) fn focused_border(border: &str) -> String {
    format!("{border}+{FOCUSED_BORDER_STYLE}")
}

/// Attribute the chrome's own paints while `/inspect` records the frame:
/// the fill, then the border ring, then the title and footer rows. A no-op
/// on an ordinary frame.
fn record_chrome(
    rects: &WinRects,
    chrome: &WinChrome,
    top: bool,
    bottom: bool,
    left: bool,
    right: bool,
) {
    let outer = rects.outer;
    if outer.is_empty() {
        return;
    }
    super::inspection::styled(Some(chrome.normal), outer);
    let border_name = if chrome.focused {
        match chrome.focus_border {
            Some(name) => name.to_string(),
            None => focused_border(chrome.border_style),
        }
    } else {
        chrome.border_style.to_string()
    };
    let strip = |area: Rect| super::inspection::styled(Some(&border_name), area);
    let inner = rects.inner;
    if inner.is_empty() {
        strip(outer);
        return;
    }
    let above = inner.y.saturating_sub(outer.y);
    let below = outer.bottom().saturating_sub(inner.bottom());
    let before = inner.x.saturating_sub(outer.x);
    let after = outer.right().saturating_sub(inner.right());
    if top && above > 0 {
        strip(Rect::new(outer.x, outer.y, outer.width, above));
    }
    if bottom && below > 0 {
        strip(Rect::new(
            outer.x,
            outer.bottom() - below,
            outer.width,
            below,
        ));
    }
    if left && before > 0 {
        strip(Rect::new(outer.x, inner.y, before, inner.height));
    }
    if right && after > 0 {
        strip(Rect::new(
            outer.right() - after,
            inner.y,
            after,
            inner.height,
        ));
    }
    if let Some(rect) = rects.title {
        super::inspection::styled_span(Some(chrome.title_style), rect.y, rect.x, rect.width);
    }
    if let Some(rect) = rects.footer {
        super::inspection::styled_span(Some(chrome.footer_style), rect.y, rect.x, rect.width);
    }
}

/// A title or footer as the chrome paints it: on a border edge it reads
/// ` text `.
pub(crate) fn edge_label(
    line: &crate::render_tree::LineNode,
    on_edge: bool,
) -> crate::render_tree::LineNode {
    if on_edge { padded(line) } else { line.clone() }
}

fn padded(line: &crate::render_tree::LineNode) -> crate::render_tree::LineNode {
    let space = || crate::render_tree::TextNode {
        fg: None,
        bg: None,
        id: None,
        text: " ".into(),
        style: None,
        min_width: None,
        caret: false,
    };
    let mut line = line.clone();
    line.spans.insert(0, space());
    line.spans.push(space());
    line
}

/// Dim or restyle every cell of `screen` painted so far, except `keep`
/// (the approval rect). With RGB colors `Dim(p)` blends toward the backdrop
/// style's background by p percent, else adds DIM.
pub(crate) fn paint_backdrop(
    frame: &mut Frame,
    screen: Rect,
    backdrop: &Backdrop,
    style: &str,
    keep: Option<Rect>,
    themes: &ThemeRegistry,
) {
    let area = screen.intersection(frame.area());
    if area.is_empty() {
        return;
    }
    let keep = keep.unwrap_or_default();
    let skip = |x: u16, y: u16| keep.contains(Position::new(x, y));
    let buf = frame.buffer_mut();
    match backdrop {
        Backdrop::None => {}
        Backdrop::Style(name) => {
            let over = themes.to_ratatui_style(name);
            for y in area.top()..area.bottom() {
                for x in area.left()..area.right() {
                    if !skip(x, y) {
                        buf[(x, y)].set_style(over);
                    }
                }
            }
        }
        Backdrop::Dim(percent) => {
            let percent = u16::from((*percent).min(100));
            let target = match themes.to_ratatui_style(style).bg {
                Some(ratatui::style::Color::Rgb(r, g, b)) => Some((r, g, b)),
                _ => None,
            };
            // A cell left to the ground blends from the ground's color, the
            // one it will show.
            let ground = themes.ground();
            let ground_bg = ground.bg.filter(|_| !ground.transparent);
            for y in area.top()..area.bottom() {
                for x in area.left()..area.right() {
                    if skip(x, y) {
                        continue;
                    }
                    let cell = &mut buf[(x, y)];
                    let Some(target) = target else {
                        cell.modifier.insert(Modifier::DIM);
                        continue;
                    };
                    if cell.fg == ratatui::style::Color::Reset
                        && let Some(fg) = ground.fg
                    {
                        cell.fg = fg;
                    }
                    if cell.bg == ratatui::style::Color::Reset
                        && let Some(bg) = ground_bg
                    {
                        cell.bg = bg;
                    } else if ground.transparent && Some(cell.bg) == ground.bg {
                        // The terminal's own background, which nothing blends.
                        cell.bg = ratatui::style::Color::Reset;
                    }
                    match cell.fg {
                        ratatui::style::Color::Rgb(r, g, b) => {
                            cell.fg = blend((r, g, b), target, percent);
                        }
                        // A terminal or palette color has no value to blend.
                        _ => cell.modifier.insert(Modifier::DIM),
                    }
                    if let ratatui::style::Color::Rgb(r, g, b) = cell.bg {
                        cell.bg = blend((r, g, b), target, percent);
                    }
                }
            }
        }
    }
}

/// `from` moved `percent` of the way to `to`.
fn blend(from: (u8, u8, u8), to: (u8, u8, u8), percent: u16) -> ratatui::style::Color {
    let mix = |a: u8, b: u8| {
        let (a, b, p) = (i32::from(a), i32::from(b), i32::from(percent));
        (a + (b - a) * p / 100) as u8
    };
    ratatui::style::Color::Rgb(mix(from.0, to.0), mix(from.1, to.1), mix(from.2, to.2))
}

/// The cells of `rect` as they stand, row by row, for [`blend_toward`].
pub(crate) fn cells_under(buf: &ratatui::buffer::Buffer, rect: Rect) -> Vec<ratatui::buffer::Cell> {
    let rect = rect.intersection(buf.area);
    let mut cells = Vec::with_capacity(usize::from(rect.width) * usize::from(rect.height));
    for y in rect.top()..rect.bottom() {
        for x in rect.left()..rect.right() {
            cells.push(buf[(x, y)].clone());
        }
    }
    cells
}

/// Move the colors of `rect` `percent` of the way to what `under` held there
/// (`cells_under` of the same rect, taken before the window painted): a
/// window fading out. Each color goes toward the background it sat on, so
/// text and box both sink into it. At 100 the cells are the old ones. A color
/// that is not RGB, or over a background that is not, has no value to move
/// and stays: that window disappears when it closes, without a fade.
pub(crate) fn blend_toward(
    buf: &mut ratatui::buffer::Buffer,
    rect: Rect,
    under: &[ratatui::buffer::Cell],
    percent: u8,
) {
    let rect = rect.intersection(buf.area);
    let mut at = under.iter();
    for y in rect.top()..rect.bottom() {
        for x in rect.left()..rect.right() {
            let Some(old) = at.next() else {
                return;
            };
            let cell = &mut buf[(x, y)];
            if percent >= 100 {
                *cell = old.clone();
                continue;
            }
            let Color::Rgb(r, g, b) = old.bg else {
                continue;
            };
            for color in [&mut cell.fg, &mut cell.bg] {
                if let Color::Rgb(fr, fg, fb) = *color {
                    *color = blend((fr, fg, fb), (r, g, b), u16::from(percent));
                }
            }
        }
    }
}

/// A title or footer: spans placed in their row at `pos`, on `style`.
pub(crate) struct ChromeLabel {
    pub line: crate::render_tree::LineNode,
    pub pos: crate::render_tree::LineAlign,
    pub style: Style,
    /// Cut with a `…` when too wide, else cut plainly.
    pub ellipsis: bool,
}

/// The background of the cells along a box's border, taken before the box
/// clears or fills them. A rounded border draws thin lines and arcs that
/// cover only part of their cell: the rest of the cell is outside the box
/// and must show what is around it, not the box's own fill, or the fill
/// reaches past the box on every side.
#[derive(Clone, Debug, Default)]
pub(crate) struct BorderUnder {
    /// The cells of the outer rect's perimeter that lie on the buffer, with
    /// their backgrounds.
    cells: Vec<(u16, u16, Color)>,
    rect: Rect,
}

impl BorderUnder {
    pub(crate) fn of(buf: &ratatui::buffer::Buffer, rect: Rect) -> Self {
        if rect.is_empty() {
            return Self::default();
        }
        let (left, right) = (rect.left(), rect.right() - 1);
        let (top, bottom) = (rect.top(), rect.bottom() - 1);
        let mut cells = Vec::new();
        let mut take = |x: u16, y: u16| {
            if let Some(cell) = buf.cell((x, y)) {
                cells.push((x, y, cell.bg));
            }
        };
        for x in left..=right {
            take(x, top);
            if bottom != top {
                take(x, bottom);
            }
        }
        for y in top + 1..bottom {
            take(left, y);
            if right != left {
                take(right, y);
            }
        }
        Self { cells, rect }
    }

    /// Give each border cell of a rounded box its old background: its lines
    /// and arcs leave part of the cell outside the box. Other borders keep
    /// the fill, except a corner that holds a rounded arc.
    pub(super) fn restore_outside(&self, buf: &mut ratatui::buffer::Buffer, border: &WinBorder) {
        if self.rect.is_empty() {
            return;
        }
        let edges = border.edges();
        let glyphs = border.glyphs();
        let rounded = matches!(border, WinBorder::Rounded);
        let (left, right) = (self.rect.left(), self.rect.right() - 1);
        let (top, bottom) = (self.rect.top(), self.rect.bottom() - 1);
        for &(x, y, bg) in &self.cells {
            let restore = if rounded {
                (y == top && edges.top)
                    || (y == bottom && edges.bottom)
                    || (x == left && edges.left)
                    || (x == right && edges.right)
            } else {
                let corner = match (x == left, x == right, y == top, y == bottom) {
                    (true, _, true, _) => Some((edges.top && edges.left, 0)),
                    (_, true, true, _) => Some((edges.top && edges.right, 2)),
                    (_, true, _, true) => Some((edges.bottom && edges.right, 4)),
                    (true, _, _, true) => Some((edges.bottom && edges.left, 6)),
                    _ => None,
                };
                corner.is_some_and(|(shown, i)| shown && matches!(glyphs[i], "╭" | "╮" | "╯" | "╰"))
            };
            if restore && let Some(cell) = buf.cell_mut((x, y)) {
                cell.bg = bg;
            }
        }
    }
}

/// Paint the chrome of `rects`: `fill` over the outer rect, the border's
/// glyphs in `border_style`, then the labels in the title and footer rows.
/// Windows, card nodes and pickers all draw their box through here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_chrome(
    buf: &mut ratatui::buffer::Buffer,
    rects: &WinRects,
    border: &WinBorder,
    fill: Style,
    border_style: Style,
    under: &BorderUnder,
    title: Option<ChromeLabel>,
    footer: Option<ChromeLabel>,
    themes: &ThemeRegistry,
) {
    let outer = rects.outer.intersection(buf.area);
    if outer.is_empty() {
        return;
    }
    // A default fill (a borderless card) changes no cell: skip the pass.
    if fill != Style::default() {
        buf.set_style(outer, fill);
    }
    paint_border(buf, rects.outer, border, border_style);
    under.restore_outside(buf, border);
    for (label, rect) in [(title, rects.title), (footer, rects.footer)] {
        if let (Some(label), Some(rect)) = (label, rect) {
            paint_label(buf, rect.intersection(outer), &label, themes);
        }
    }
}

/// Where a [`ScrollSpan`]'s offset is counted from. The transcript counts
/// from the live bottom (offset 0 is the newest row); a picker counts from
/// the top (its first visible index).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScrollOrigin {
    Bottom,
    Top,
}

/// Where a scrolled list stands: how far in it is, how much it holds, how
/// much of it shows. Every scrollbar the UI paints is this triple.
pub(super) struct ScrollSpan {
    /// How far in the list the window is, counted from `origin`.
    pub(super) offset: u64,
    pub(super) origin: ScrollOrigin,
    pub(super) total: u64,
    pub(super) viewport: u64,
}

/// Paint one scrollbar: a window of `viewport` rows over `total` rows,
/// `offset` of them before it (counted from the span's origin), in `rect`'s outer column (`left`, or the
/// right one). The thumb covers the share of the bar the viewport covers
/// of the content, never less than `min_thumb` rows. The glyphs come from
/// `rb.opt.ui.scrollbar`; the styles are the caller's track and thumb
/// groups. The transcript, the model picker and the picker list share this.
pub(super) fn paint_scrollbar(
    frame: &mut Frame,
    rect: Rect,
    left: bool,
    span: ScrollSpan,
    glyphs: &crate::lua::ScrollbarOptions,
    track: Style,
    thumb: Style,
) {
    if rect.height == 0 || rect.width == 0 || span.total == 0 {
        return;
    }
    let (top, thumb_rows) = thumb_rows_of(&span, u64::from(rect.height), glyphs.min_thumb);
    let x = if left {
        rect.x
    } else {
        rect.right().saturating_sub(1)
    };
    let buf = frame.buffer_mut();
    for row in 0..rect.height {
        let in_thumb = u64::from(row) >= top && u64::from(row) < top + thumb_rows;
        let text = if in_thumb {
            glyphs.thumb.as_str()
        } else {
            glyphs.track.as_str()
        };
        let symbol = if text.is_empty() { " " } else { text };
        let style = if in_thumb { thumb } else { track };
        if let Some(cell) = buf.cell_mut(Position { x, y: rect.y + row }) {
            cell.set_symbol(symbol);
            cell.set_style(style);
        }
    }
}

/// The thumb of a bar `height` rows tall: its first row and its length.
fn thumb_rows_of(span: &ScrollSpan, height: u64, min_thumb: u32) -> (u64, u64) {
    let (offset, total, viewport) = (span.offset, span.total, span.viewport);
    let room = (total - viewport.min(total)).max(1);
    let thumb_rows = u64::from(min_thumb)
        .max(height.saturating_mul(viewport.min(total)) / total.max(1))
        .min(height);
    let before = match span.origin {
        ScrollOrigin::Top => offset.min(room),
        ScrollOrigin::Bottom => room - offset.min(room),
    };
    (
        (height - thumb_rows).saturating_mul(before) / room,
        thumb_rows,
    )
}

/// One glyph as it may be painted: a cell wide and without controls, else a
/// blank.
fn glyph(symbol: &str) -> &str {
    if !symbol.contains(char::is_control) && UnicodeWidthStr::width(symbol) == 1 {
        symbol
    } else {
        " "
    }
}

fn paint_border(buf: &mut ratatui::buffer::Buffer, rect: Rect, border: &WinBorder, style: Style) {
    let edges = border.edges();
    if rect.is_empty() || edges == crate::win_geometry::Edges::default() {
        return;
    }
    // Each glyph checked once, not once a cell.
    let raw = border.glyphs();
    let g: [&str; 8] = std::array::from_fn(|i| if raw[i].is_empty() { "" } else { glyph(raw[i]) });
    let (left, right) = (rect.left(), rect.right() - 1);
    let (top, bottom) = (rect.top(), rect.bottom() - 1);
    // Cells past the buffer are left out: a rect cut by the screen keeps
    // its sides where they are.
    let mut put = |x: u16, y: u16, symbol: &str| {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(symbol);
            cell.set_style(style);
        }
    };
    if edges.top {
        for x in left..=right {
            put(x, top, g[1]);
        }
    }
    if edges.bottom {
        for x in left..=right {
            put(x, bottom, g[5]);
        }
    }
    if edges.left {
        for y in top..=bottom {
            put(left, y, g[7]);
        }
    }
    if edges.right {
        for y in top..=bottom {
            put(right, y, g[3]);
        }
    }
    // A corner shows where both of its sides do. An empty one continues its
    // row.
    let corners = [
        (edges.top && edges.left, left, top, g[0], g[1]),
        (edges.top && edges.right, right, top, g[2], g[1]),
        (edges.bottom && edges.right, right, bottom, g[4], g[5]),
        (edges.bottom && edges.left, left, bottom, g[6], g[5]),
    ];
    for (shown, x, y, symbol, row) in corners {
        if shown {
            put(x, y, if symbol.is_empty() { row } else { symbol });
        }
    }
}

/// A label painted on an edge row of an already painted window, beside the
/// chrome's own title or footer (which the caller spaces off the corner
/// with [`edge_label`]).
pub(crate) fn paint_edge_label(
    frame: &mut Frame,
    rect: Rect,
    label: &ChromeLabel,
    themes: &ThemeRegistry,
) {
    paint_label(frame.buffer_mut(), rect, label, themes);
}

fn paint_label(
    buf: &mut ratatui::buffer::Buffer,
    rect: Rect,
    label: &ChromeLabel,
    themes: &ThemeRegistry,
) {
    if rect.is_empty() {
        return;
    }
    let base = match &label.line.style {
        Some(name) => label.style.patch(themes.to_ratatui_style(name)),
        None => label.style,
    };
    let mut spans: Vec<(String, Style)> = label
        .line
        .spans
        .iter()
        .map(|span| {
            // Nearly every label is plain text: copy it as it is.
            let text: String = if span.text.chars().any(char::is_control) {
                crate::render_tree::sanitize_text(&span.text)
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect()
            } else {
                span.text.clone()
            };
            let style = match &span.style {
                Some(name) => base.patch(themes.to_ratatui_style(name)),
                None => base,
            };
            (text, style)
        })
        .filter(|(text, _)| !text.is_empty())
        .collect();
    let room = usize::from(rect.width);
    let total: usize = spans.iter().map(|(t, _)| crate::text::width(t)).sum();
    if total > room {
        spans = cut_spans(spans, room, label.ellipsis);
    }
    let used: usize = spans.iter().map(|(t, _)| crate::text::width(t)).sum();
    let free = room.saturating_sub(used) as u16;
    let mut x = rect.x
        + match label.pos {
            crate::render_tree::LineAlign::Left => 0,
            crate::render_tree::LineAlign::Center => free / 2,
            crate::render_tree::LineAlign::Right => free,
        };
    for (text, style) in spans {
        let left = usize::from(rect.right().saturating_sub(x));
        if left == 0 {
            break;
        }
        x = buf.set_stringn(x, rect.y, &text, left, style).0;
    }
}

/// `spans` cut to `room` columns, the last kept span ending in `…` when
/// `ellipsis`.
fn cut_spans(spans: Vec<(String, Style)>, room: usize, ellipsis: bool) -> Vec<(String, Style)> {
    use unicode_segmentation::UnicodeSegmentation;
    let keep = if ellipsis {
        room.saturating_sub(1)
    } else {
        room
    };
    let mut out: Vec<(String, Style)> = Vec::new();
    let mut used = 0;
    'spans: for (text, style) in spans {
        let mut part = String::new();
        for g in text.graphemes(true) {
            let w = crate::text::width(g);
            if used + w > keep {
                if !part.is_empty() {
                    out.push((part, style));
                }
                break 'spans;
            }
            used += w;
            part.push_str(g);
        }
        out.push((part, style));
    }
    if ellipsis && room > 0 {
        let style = out.last().map_or(Style::default(), |(_, s)| *s);
        out.push(("\u{2026}".into(), style));
    }
    out
}

/// A `width` by `height` box in the middle of `area`, shrunk to fit it.
pub(super) fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

/// Clear `rect`, draw the box and its title, and return the room inside:
/// the border and one column of padding on each side are taken off.
pub(super) fn open(frame: &mut Frame, rect: Rect, title: &str, styles: &OverlayStyles) -> Rect {
    super::inspection::region("overlay", title, rect);
    let rect = rect.intersection(frame.area());
    let under = BorderUnder::of(frame.buffer_mut(), rect);
    frame.render_widget(Clear, rect);
    let padding = Padding {
        left: 1,
        right: 1,
        ..Padding::default()
    };
    let rects = chrome_rects(rect, &WinBorder::Rounded, padding, true, false);
    paint_chrome(
        frame.buffer_mut(),
        &rects,
        &WinBorder::Rounded,
        Style::default(),
        styles.border,
        &under,
        Some(plain_label(format!(" {title} "), styles.title)),
        None,
        &ThemeRegistry::default(),
    );
    rects.inner
}

/// A label of one unstyled span, cut plainly, at the left.
pub(crate) fn plain_label(text: String, style: Style) -> ChromeLabel {
    ChromeLabel {
        line: crate::render_tree::LineNode {
            id: None,
            spans: vec![crate::render_tree::TextNode {
                fg: None,
                bg: None,
                id: None,
                text,
                style: None,
                min_width: None,
                caret: false,
            }],
            style: None,
            align: Default::default(),
            fill: None,
        },
        pos: Default::default(),
        style,
        ellipsis: false,
    }
}

/// Picker geometry followed by shared overlay chrome.
pub(super) fn picker_open(
    frame: &mut Frame,
    rect: Rect,
    title: &str,
    styles: &OverlayStyles,
    policy: &crate::lua::PickerPresentation,
) -> Rect {
    let area = frame.area();
    let available = area.inner(Margin {
        horizontal: policy.margin.min(area.width / 2),
        vertical: policy.margin.min(area.height / 2),
    });
    let width = policy.width.unwrap_or(rect.width).min(available.width);
    let height = policy.height.unwrap_or(rect.height).min(available.height);
    let mut rect = centered(available, width, height);
    if let Some(top) = policy.top {
        rect.y = (area.y + (u32::from(area.height) * u32::from(top) / 100) as u16)
            .clamp(available.y, available.bottom().saturating_sub(height));
    }
    presentation_open(frame, rect, title, styles, policy)
}

/// Shared chrome for viewport-anchored plugin modals and pickers.
pub(super) fn presentation_open(
    frame: &mut Frame,
    rect: Rect,
    title: &str,
    styles: &OverlayStyles,
    policy: &crate::lua::PickerPresentation,
) -> Rect {
    let area = frame.area();
    if policy.dim_backdrop {
        // No theme backdrop color: the plain DIM pass it always was.
        paint_backdrop(
            frame,
            area,
            &Backdrop::Dim(100),
            "",
            None,
            &ThemeRegistry::default(),
        );
    }
    super::inspection::region("overlay", title, rect);
    let rect = rect.intersection(area);
    let under = BorderUnder::of(frame.buffer_mut(), rect);
    frame.render_widget(Clear, rect);
    let border = match policy.border.as_str() {
        "none" => WinBorder::None,
        "plain" => WinBorder::Plain,
        "double" => WinBorder::Double,
        _ => WinBorder::Rounded,
    };
    let on_border = policy.title == "border";
    let padding = Padding {
        left: policy.padding,
        right: policy.padding,
        ..Padding::default()
    };
    let rects = chrome_rects(rect, &border, padding, on_border, false);
    paint_chrome(
        frame.buffer_mut(),
        &rects,
        &border,
        styles.background,
        styles.border,
        &under,
        on_border.then(|| plain_label(format!(" {title} "), styles.title)),
        None,
        &ThemeRegistry::default(),
    );
    let mut inner = rects.inner;
    if policy.title == "row" && inner.height > 0 {
        frame.render_widget(
            Paragraph::new(title).style(styles.title),
            Rect { height: 1, ..inner },
        );
        inner.y = inner.y.saturating_add(1);
        inner.height = inner.height.saturating_sub(1);
    }
    inner
}

/// One row of key hints: the key in the key style, what it does in the
/// hint group. `("enter", "select")` reads `enter select`.
pub(super) fn hints(pairs: &[(&str, &str)], styles: &OverlayStyles) -> Line<'static> {
    let mut spans = Vec::with_capacity(pairs.len() * 3);
    for (i, (key, what)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("   ", styles.hint));
        }
        spans.push(Span::styled((*key).to_string(), styles.key));
        spans.push(Span::styled(format!(" {what}"), styles.hint));
    }
    Line::from(spans)
}

/// `text` padded with spaces to `width` columns.
pub(super) fn pad_to(text: &str, width: usize) -> String {
    let used = text.width();
    format!("{text}{}", " ".repeat(width.saturating_sub(used)))
}

/// A row of the list: `spans` on `base`, padded to the full width so a
/// selected row is a solid bar.
pub(super) fn bar(spans: Vec<Span<'static>>, base: Style, width: u16) -> Line<'static> {
    let used: usize = spans.iter().map(|s| s.content.width()).sum();
    let mut spans: Vec<Span<'static>> = spans
        .into_iter()
        .map(|s| Span::styled(s.content, base.patch(s.style)))
        .collect();
    spans.push(Span::styled(
        " ".repeat((width as usize).saturating_sub(used)),
        base,
    ));
    Line::from(spans)
}

impl TuiRuntime {
    pub(super) fn overlay_styles(&self) -> OverlayStyles {
        let themes = self.lua.registries.themes.lock().unwrap();
        OverlayStyles::resolve(&themes)
    }

    /// The picker surface's options (`rb.opt.ui.picker`) as a frame paints
    /// them.
    pub(super) fn picker_options(&self) -> crate::lua::PickerOptions {
        self.lua
            .registries
            .options
            .lock()
            .map(|options| options.picker.clone())
            .unwrap_or_default()
    }

    /// Read the picker options under the lock, without cloning their maps.
    pub(super) fn with_picker_options<T: Default>(
        &self,
        read: impl FnOnce(&crate::lua::PickerOptions) -> T,
    ) -> T {
        self.lua
            .registries
            .options
            .lock()
            .map(|options| read(&options.picker))
            .unwrap_or_default()
    }

    /// The glyphs every scrollbar draws (`rb.opt.ui.scrollbar`).
    pub(super) fn scrollbar_options(&self) -> crate::lua::ScrollbarOptions {
        self.lua
            .registries
            .options
            .lock()
            .map(|options| options.scrollbar.clone())
            .unwrap_or_default()
    }

    /// The query line's prefix of picker `id`: what its presentation names,
    /// else its own entry of `rb.opt.ui.picker.prompts`, else the shared
    /// `prompt`.
    pub(super) fn picker_prompt(
        &self,
        policy: &crate::lua::PickerPresentation,
        id: &str,
    ) -> String {
        if let Some(prefix) = &policy.query_prefix {
            return prefix.clone();
        }
        self.with_picker_options(|options| {
            options
                .prompts
                .get(id)
                .cloned()
                .unwrap_or_else(|| options.prompt.clone())
        })
    }

    pub(super) fn picker_styles(&self, policy: &crate::lua::PickerPresentation) -> OverlayStyles {
        let themes = self.lua.registries.themes.lock().unwrap();
        let mut styles = OverlayStyles::resolve(&themes);
        for (key, value) in &policy.styles {
            let target = match key.as_str() {
                "border" => &mut styles.border,
                "title" => &mut styles.title,
                "item" => &mut styles.item,
                "dim" => &mut styles.dim,
                "selected" => &mut styles.selected,
                "matched" => &mut styles.matched,
                "background" => &mut styles.background,
                "query" => &mut styles.query,
                "prompt" => &mut styles.prompt,
                "section" => &mut styles.section,
                "hint" => &mut styles.hint,
                "current" => &mut styles.current,
                _ => continue,
            };
            *target = themes.to_ratatui_style(value);
        }
        styles
    }

    /// A modal a Lua command opened by kind and nothing draws: its box.
    pub(super) fn draw_empty_modal(&mut self, frame: &mut Frame, area: Rect, kind: &str) {
        let styles = self.overlay_styles();
        let width = area.width.saturating_sub(8).max(20);
        let height = 10u16.min(area.height.saturating_sub(4)).max(3);
        open(frame, centered(area, width, height), kind, &styles);
    }
}

#[cfg(test)]
mod tests {
    use super::{ScrollOrigin, ScrollSpan, thumb_rows_of};

    fn thumb(origin: ScrollOrigin, offset: u64, total: u64, viewport: u64) -> (u64, u64) {
        thumb_rows_of(
            &ScrollSpan {
                offset,
                origin,
                total,
                viewport,
            },
            10,
            1,
        )
    }

    #[test]
    fn a_picker_thumb_starts_at_the_top_and_ends_at_the_bottom() {
        // total 40, viewport 10, bar 10 rows: a 2-row thumb.
        assert_eq!(thumb(ScrollOrigin::Top, 0, 40, 10), (0, 2));
        assert_eq!(thumb(ScrollOrigin::Top, 15, 40, 10), (4, 2));
        assert_eq!(thumb(ScrollOrigin::Top, 30, 40, 10), (8, 2));
        // Past the end clamps.
        assert_eq!(thumb(ScrollOrigin::Top, 99, 40, 10), (8, 2));
    }

    #[test]
    fn the_transcript_thumb_counts_from_the_bottom() {
        assert_eq!(thumb(ScrollOrigin::Bottom, 0, 40, 10), (8, 2));
        assert_eq!(thumb(ScrollOrigin::Bottom, 30, 40, 10), (0, 2));
    }

    #[test]
    fn a_list_that_fits_fills_the_bar_from_either_origin() {
        for origin in [ScrollOrigin::Top, ScrollOrigin::Bottom] {
            assert_eq!(thumb(origin, 0, 8, 10), (0, 10));
            assert_eq!(thumb(origin, 0, 10, 10), (0, 10));
        }
    }

    use super::*;

    #[test]
    fn a_box_is_centered_and_never_larger_than_the_screen() {
        let area = Rect::new(0, 0, 80, 24);
        assert_eq!(centered(area, 40, 10), Rect::new(20, 7, 40, 10));
        assert_eq!(centered(area, 200, 100), area);
    }

    #[test]
    fn hints_read_key_then_action() {
        let styles = OverlayStyles::resolve(&ThemeRegistry::default());
        let line = hints(&[("enter", "select"), ("esc", "close")], &styles);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "enter select   esc close");
    }
}
