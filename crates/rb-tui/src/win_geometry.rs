//! Where a `rb.ui.win` window goes: its target, size, anchor, flip, clamp,
//! the approval rect it must stay out of, and the docks that take an edge of
//! the screen from the layout.
//!
//! Pure functions over rects. The frame loop calls them with this frame's
//! geometry; nothing here draws or reads the runtime.

use ratatui::layout::{Position, Rect};
use std::collections::HashMap;

pub type WinId = u64;

/// A point of a rect. Rects use exclusive edges: `NW = (x, y)`,
/// `SE = (x + w, y + h)`, centers floor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    NW,
    N,
    NE,
    W,
    C,
    E,
    SW,
    S,
    SE,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Relative {
    Editor,
    Cursor,
    Panel(String),
    Win(WinId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dock {
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinSize {
    Cells(u16),
    Percent(u16),
    Fit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinLimit {
    Cells(u16),
    Percent(u16),
}

/// nvim order: top-left, top, top-right, right, bottom-right, bottom,
/// bottom-left, left. An empty edge string (index 1, 3, 5, 7) drops that side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WinBorder {
    None,
    Plain,
    Rounded,
    Double,
    Thick,
    Horizontal,
    Custom(Box<[String; 8]>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Padding {
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
    pub left: u16,
}

impl Padding {
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinGeometry {
    pub relative: Relative,
    pub anchor: Anchor,
    pub at: Anchor,
    pub row: i16,
    pub col: i16,
    pub width: WinSize,
    pub height: WinSize,
    pub min_width: Option<u16>,
    pub max_width: Option<WinLimit>,
    pub min_height: Option<u16>,
    pub max_height: Option<WinLimit>,
    pub border: WinBorder,
    pub padding: Padding,
    pub dock: Option<Dock>,
    /// Whether a title and a footer take a row when the border has no edge there.
    pub title: bool,
    pub footer: bool,
}

pub struct GeometryCtx<'a> {
    pub screen: Rect,
    /// The input cursor cell this frame, when it shows.
    pub cursor: Option<Position>,
    pub panels: &'a HashMap<String, Rect>,
    /// Outer rects: this frame for windows already solved, else last frame.
    pub wins: &'a HashMap<WinId, Rect>,
    /// The approval card and the input under review. Nothing may overlap it.
    pub avoid: Option<Rect>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinRects {
    pub outer: Rect,
    /// Content: outer minus border, title/footer rows and padding.
    pub inner: Rect,
    /// Where the title text goes (border row minus corners, or the first row).
    pub title: Option<Rect>,
    pub footer: Option<Rect>,
}

impl WinRects {
    pub fn is_visible(&self) -> bool {
        !self.outer.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Borders
// ---------------------------------------------------------------------------

/// Which sides of a border are drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Edges {
    pub top: bool,
    pub right: bool,
    pub bottom: bool,
    pub left: bool,
}

const PLAIN: [&str; 8] = ["┌", "─", "┐", "│", "┘", "─", "└", "│"];
const ROUNDED: [&str; 8] = ["╭", "─", "╮", "│", "╯", "─", "╰", "│"];
const DOUBLE: [&str; 8] = ["╔", "═", "╗", "║", "╝", "═", "╚", "║"];
const THICK: [&str; 8] = ["┏", "━", "┓", "┃", "┛", "━", "┗", "┃"];
const HORIZONTAL: [&str; 8] = ["", "─", "", "", "", "─", "", ""];
const NONE: [&str; 8] = [""; 8];

impl WinBorder {
    /// The eight glyphs in nvim order. An empty string is a side or corner
    /// that is not drawn.
    pub fn glyphs(&self) -> [&str; 8] {
        match self {
            Self::None => NONE,
            Self::Plain => PLAIN,
            Self::Rounded => ROUNDED,
            Self::Double => DOUBLE,
            Self::Thick => THICK,
            Self::Horizontal => HORIZONTAL,
            Self::Custom(chars) => std::array::from_fn(|i| chars[i].as_str()),
        }
    }

    pub fn edges(&self) -> Edges {
        let glyphs = self.glyphs();
        Edges {
            top: !glyphs[1].is_empty(),
            right: !glyphs[3].is_empty(),
            bottom: !glyphs[5].is_empty(),
            left: !glyphs[7].is_empty(),
        }
    }
}

/// The rects of a window's chrome inside `outer`: the border, a title row
/// (on the top edge, or the first row inside when there is no top edge), a
/// footer row likewise at the bottom, then padding. Shared by windows, card
/// nodes and pickers, so all three put their title in the same cells.
pub fn chrome_rects(
    outer: Rect,
    border: &WinBorder,
    padding: Padding,
    title: bool,
    footer: bool,
) -> WinRects {
    if outer.is_empty() {
        return WinRects::default();
    }
    let edges = border.edges();
    let (l, r) = (u16::from(edges.left), u16::from(edges.right));
    let (t, b) = (u16::from(edges.top), u16::from(edges.bottom));
    // Inside the side edges: the columns a title, footer and content share.
    let x = outer.x.saturating_add(l).min(outer.right());
    let width = outer.width.saturating_sub(l + r);
    let mut top = outer.y.saturating_add(t).min(outer.bottom());
    let mut bottom = outer.bottom().saturating_sub(b).max(top);

    let row = |y: u16| Rect::new(x, y, width, 1);
    let title_rect = if !title || width == 0 {
        None
    } else if edges.top {
        Some(row(outer.y))
    } else if top < bottom {
        let rect = row(top);
        top += 1;
        Some(rect)
    } else {
        None
    };
    let footer_rect = if !footer || width == 0 {
        None
    } else if edges.bottom && outer.height >= 2 {
        Some(row(outer.bottom() - 1))
    } else if !edges.bottom && top < bottom {
        bottom -= 1;
        Some(row(bottom))
    } else {
        None
    };

    let ix = x.saturating_add(padding.left).min(x + width);
    let iw = width.saturating_sub(padding.left.saturating_add(padding.right));
    let iy = top.saturating_add(padding.top).min(bottom);
    let ih = (bottom - top).saturating_sub(padding.top.saturating_add(padding.bottom));
    WinRects {
        outer,
        inner: Rect::new(ix, iy, iw, ih),
        title: title_rect,
        footer: footer_rect,
    }
}

/// Columns and rows the chrome takes: border, title and footer rows, padding.
fn chrome_size(spec: &WinGeometry) -> (u16, u16) {
    let edges = spec.border.edges();
    let p = spec.padding;
    let w = u16::from(edges.left) + u16::from(edges.right) + p.left.saturating_add(p.right);
    let h = u16::from(edges.top)
        + u16::from(edges.bottom)
        + u16::from(spec.title && !edges.top)
        + u16::from(spec.footer && !edges.bottom);
    (w, h.saturating_add(p.top.saturating_add(p.bottom)))
}

// ---------------------------------------------------------------------------
// Floating windows
// ---------------------------------------------------------------------------

/// `fit(max_w, max_h)` gets the inner area the content may use (exact on an
/// axis that is not `Fit`, the largest allowed on one that is) and returns
/// the content size it wants. Called at most once, and only when width or
/// height is `Fit`. A floating spec only: `dock` is ignored here.
pub fn solve(
    spec: &WinGeometry,
    ctx: &GeometryCtx,
    fit: impl FnOnce(u16, u16) -> (u16, u16),
) -> WinRects {
    let screen = ctx.screen;
    if screen.is_empty() {
        return WinRects::default();
    }
    let Some(target) = target_rect(&spec.relative, ctx) else {
        return WinRects::default();
    };
    let basis = match spec.relative {
        Relative::Cursor => screen,
        _ => target,
    };
    let (width, height) = size(spec, basis, screen, fit);
    if width == 0 || height == 0 {
        return WinRects::default();
    }

    let flips = !matches!(spec.relative, Relative::Editor);
    let x = place_axis(
        target.x,
        target.width,
        width,
        column(spec.at),
        column(spec.anchor),
        spec.col,
        screen.x,
        screen.width,
        flips,
    );
    let y = place_axis(
        target.y,
        target.height,
        height,
        line(spec.at),
        line(spec.anchor),
        spec.row,
        screen.y,
        screen.height,
        flips,
    );
    let mut outer = Rect::new(x, y, width, height);
    if let Some(avoid) = ctx.avoid.map(|a| a.intersection(screen)) {
        match keep_out(outer, avoid, screen) {
            Some(rect) => outer = rect,
            None => return WinRects::default(),
        }
    }
    chrome_rects(outer, &spec.border, spec.padding, spec.title, spec.footer)
}

fn target_rect(relative: &Relative, ctx: &GeometryCtx) -> Option<Rect> {
    let rect = match relative {
        Relative::Editor => ctx.screen,
        Relative::Cursor => {
            let cursor = ctx.cursor?;
            Rect::new(cursor.x, cursor.y, 1, 1)
        }
        Relative::Panel(id) => *ctx.panels.get(id)?,
        Relative::Win(id) => *ctx.wins.get(id)?,
    };
    (!rect.is_empty()).then_some(rect)
}

fn resolve_size(size: WinSize, basis: u16) -> Option<u16> {
    match size {
        WinSize::Cells(n) => Some(n),
        WinSize::Percent(p) => Some(percent(basis, p)),
        WinSize::Fit => None,
    }
}

fn resolve_limit(limit: WinLimit, basis: u16) -> u16 {
    match limit {
        WinLimit::Cells(n) => n,
        WinLimit::Percent(p) => percent(basis, p),
    }
}

/// `p` percent of `basis`, floored, at least one cell of a non-empty basis.
fn percent(basis: u16, p: u16) -> u16 {
    let p = u32::from(p.min(100));
    if p == 0 || basis == 0 {
        return 0;
    }
    ((u32::from(basis) * p / 100) as u16).max(1)
}

/// Clamp to `min`, then `max`, then the screen.
fn clamp_len(len: u16, min: Option<u16>, max: Option<u16>, screen: u16) -> u16 {
    let len = min.map_or(len, |min| len.max(min));
    let len = max.map_or(len, |max| len.min(max));
    len.min(screen)
}

/// The outer size, before placement. `Fit` asks `fit` for the content size
/// and adds the chrome.
fn size(
    spec: &WinGeometry,
    basis: Rect,
    screen: Rect,
    fit: impl FnOnce(u16, u16) -> (u16, u16),
) -> (u16, u16) {
    let (chrome_w, chrome_h) = chrome_size(spec);
    let max_w = spec.max_width.map(|l| resolve_limit(l, basis.width));
    let max_h = spec.max_height.map(|l| resolve_limit(l, basis.height));
    let clamp_w = |w: u16| clamp_len(w, spec.min_width, max_w, screen.width);
    let clamp_h = |h: u16| clamp_len(h, spec.min_height, max_h, screen.height);
    let fixed_w = resolve_size(spec.width, basis.width).map(clamp_w);
    let fixed_h = resolve_size(spec.height, basis.height).map(clamp_h);
    if let (Some(w), Some(h)) = (fixed_w, fixed_h) {
        return (w, h);
    }
    // The largest a fitted axis may grow to: its max, else the screen.
    let room_w = fixed_w.unwrap_or_else(|| clamp_w(u16::MAX));
    let room_h = fixed_h.unwrap_or_else(|| clamp_h(u16::MAX));
    let (content_w, content_h) = fit(
        room_w.saturating_sub(chrome_w),
        room_h.saturating_sub(chrome_h),
    );
    let w = fixed_w.unwrap_or_else(|| clamp_w(content_w.saturating_add(chrome_w)));
    let h = fixed_h.unwrap_or_else(|| clamp_h(content_h.saturating_add(chrome_h)));
    (w, h)
}

/// 0 for the start of an axis, 1 for its middle, 2 for its end.
fn column(anchor: Anchor) -> u8 {
    match anchor {
        Anchor::NW | Anchor::W | Anchor::SW => 0,
        Anchor::N | Anchor::C | Anchor::S => 1,
        Anchor::NE | Anchor::E | Anchor::SE => 2,
    }
}

fn line(anchor: Anchor) -> u8 {
    match anchor {
        Anchor::NW | Anchor::N | Anchor::NE => 0,
        Anchor::W | Anchor::C | Anchor::E => 1,
        Anchor::SW | Anchor::S | Anchor::SE => 2,
    }
}

fn point(start: i32, len: i32, at: u8) -> i32 {
    match at {
        0 => start,
        1 => start + len / 2,
        _ => start + len,
    }
}

/// Where the window starts on one axis: its `anchor` point on the target's
/// `at` point, plus `offset`. With `flips`, an overflow mirrors both points
/// and the offset when that overflows less. Then shifted inside the screen.
#[allow(clippy::too_many_arguments)]
fn place_axis(
    target: u16,
    target_len: u16,
    len: u16,
    at: u8,
    anchor: u8,
    offset: i16,
    screen: u16,
    screen_len: u16,
    flips: bool,
) -> u16 {
    let (target, target_len, len) = (i32::from(target), i32::from(target_len), i32::from(len));
    let (lo, hi) = (i32::from(screen), i32::from(screen) + i32::from(screen_len));
    let start = |at: u8, anchor: u8, offset: i32| {
        point(target, target_len, at) - point(0, len, anchor) + offset
    };
    let overflow = |start: i32| (lo - start).max(0) + (start + len - hi).max(0);
    let mut pos = start(at, anchor, i32::from(offset));
    if flips && overflow(pos) > 0 {
        let flipped = start(2 - at, 2 - anchor, -i32::from(offset));
        if overflow(flipped) < overflow(pos) {
            pos = flipped;
        }
    }
    // `len` never exceeds the screen, so the range is not empty.
    pos.clamp(lo, (hi - len).max(lo)) as u16
}

/// `rect` moved or cut so it does not touch `avoid`: the nearest shift that
/// clears it and stays on the screen, else the rect cut down to the largest
/// band of the screen outside `avoid`, else nothing.
fn keep_out(rect: Rect, avoid: Rect, screen: Rect) -> Option<Rect> {
    if avoid.is_empty() || rect.intersection(avoid).is_empty() {
        return Some(rect);
    }
    let fits = |r: &Rect| {
        r.x >= screen.x
            && r.right() <= screen.right()
            && r.y >= screen.y
            && r.bottom() <= screen.bottom()
    };
    let mut shifts: Vec<(u32, Rect)> = Vec::with_capacity(4);
    if let Some(y) = avoid.y.checked_sub(rect.height) {
        shifts.push((u32::from(rect.y - y), Rect { y, ..rect }));
    }
    shifts.push((
        u32::from(avoid.bottom() - rect.y),
        Rect {
            y: avoid.bottom(),
            ..rect
        },
    ));
    if let Some(x) = avoid.x.checked_sub(rect.width) {
        shifts.push((u32::from(rect.x - x), Rect { x, ..rect }));
    }
    shifts.push((
        u32::from(avoid.right() - rect.x),
        Rect {
            x: avoid.right(),
            ..rect
        },
    ));
    // Stable: on a tie, up before down before left before right.
    if let Some((_, best)) = shifts
        .into_iter()
        .filter(|(_, r)| fits(r))
        .min_by_key(|(distance, _)| *distance)
    {
        return Some(best);
    }

    let bands = [
        Rect::new(screen.x, screen.y, screen.width, avoid.y - screen.y),
        Rect::new(
            screen.x,
            avoid.bottom(),
            screen.width,
            screen.bottom() - avoid.bottom(),
        ),
        Rect::new(screen.x, screen.y, avoid.x - screen.x, screen.height),
        Rect::new(
            avoid.right(),
            screen.y,
            screen.right() - avoid.right(),
            screen.height,
        ),
    ];
    let band = bands
        .into_iter()
        .filter(|b| !b.is_empty())
        .max_by_key(|b| b.area())?;
    let width = rect.width.min(band.width);
    let height = rect.height.min(band.height);
    let x = rect.x.clamp(band.x, band.right() - width);
    let y = rect.y.clamp(band.y, band.bottom() - height);
    Some(Rect::new(x, y, width, height))
}

// ---------------------------------------------------------------------------
// Docks
// ---------------------------------------------------------------------------

/// Rows the layout keeps whatever the top and bottom docks ask for.
pub const DOCK_LAYOUT_MIN_ROWS: u16 = 5;
/// Columns the layout keeps whatever the left and right docks ask for.
pub const DOCK_LAYOUT_MIN_COLS: u16 = 20;

/// Docked windows in open order. Each takes its edge of what the earlier ones
/// left. Returns the area the layout gets and each dock's rects. With
/// `yield_all` (an approval is up) the layout gets `screen` and no dock shows.
/// A dock's size on its docked axis is never `Fit` (the host rejects it).
///
/// A dock spans the whole of what is left on its other axis. Its percent
/// size and limits are of what the earlier docks left. It never cuts the
/// layout below [`DOCK_LAYOUT_MIN_ROWS`] or [`DOCK_LAYOUT_MIN_COLS`]; a dock
/// with no room left is not visible.
pub fn solve_docks(
    screen: Rect,
    docks: &[(WinId, &WinGeometry)],
    yield_all: bool,
) -> (Rect, Vec<(WinId, WinRects)>) {
    let mut left = screen;
    let mut out = Vec::with_capacity(docks.len());
    for (id, spec) in docks {
        let Some(dock) = spec.dock.filter(|_| !yield_all) else {
            out.push((*id, WinRects::default()));
            continue;
        };
        let vertical = matches!(dock, Dock::Top | Dock::Bottom);
        let (avail, keep, size, min, max) = if vertical {
            (
                left.height,
                DOCK_LAYOUT_MIN_ROWS,
                spec.height,
                spec.min_height,
                spec.max_height,
            )
        } else {
            (
                left.width,
                DOCK_LAYOUT_MIN_COLS,
                spec.width,
                spec.min_width,
                spec.max_width,
            )
        };
        let room = avail.saturating_sub(keep);
        let wanted = resolve_size(size, avail).unwrap_or(0);
        let len = clamp_len(wanted, min, max.map(|l| resolve_limit(l, avail)), room);
        if len == 0 {
            out.push((*id, WinRects::default()));
            continue;
        }
        let rect = match dock {
            Dock::Top => {
                let rect = Rect {
                    height: len,
                    ..left
                };
                left.y += len;
                left.height -= len;
                rect
            }
            Dock::Bottom => {
                left.height -= len;
                Rect {
                    y: left.bottom(),
                    height: len,
                    ..left
                }
            }
            Dock::Left => {
                let rect = Rect { width: len, ..left };
                left.x += len;
                left.width -= len;
                rect
            }
            Dock::Right => {
                left.width -= len;
                Rect {
                    x: left.right(),
                    width: len,
                    ..left
                }
            }
        };
        out.push((
            *id,
            chrome_rects(rect, &spec.border, spec.padding, spec.title, spec.footer),
        ));
    }
    (left, out)
}

#[cfg(test)]
#[path = "win_geometry_tests.rs"]
mod tests;
