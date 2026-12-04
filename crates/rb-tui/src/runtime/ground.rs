//! The theme's ground under every frame: the palette's `bg` and `fg` on each
//! cell no style colored, as Neovim paints `Normal`. One pass over the
//! frame's cells after it is drawn, so a `Clear`, a reset style or a renderer
//! that sets no colors all end on the theme's surface.

use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use ratatui::style::Color;

use super::convert::Ground;

/// Lay `ground` under the cells of `area`. Opaque: a cell with the
/// terminal's background takes the palette's `bg`. Transparent: a cell with it
/// gives it back to the terminal, so a style that names the theme's
/// background (a statusline, a panel) shows through too. Either way a cell
/// with the terminal's foreground takes the palette's `fg`.
pub(crate) fn paint_ground(buffer: &mut Buffer, area: Rect, ground: Ground) {
    if ground.bg.is_none() && ground.fg.is_none() {
        return;
    }
    let paint = |cell: &mut Cell| {
        if let Some(bg) = ground.bg {
            if ground.transparent {
                if cell.bg == bg {
                    cell.bg = Color::Reset;
                }
            } else if cell.bg == Color::Reset {
                cell.bg = bg;
            }
        }
        if let Some(fg) = ground.fg
            && cell.fg == Color::Reset
        {
            cell.fg = fg;
        }
    };
    let area = area.intersection(buffer.area);
    if area == buffer.area {
        buffer.content.iter_mut().for_each(&paint);
        return;
    }
    for position in area.positions() {
        paint(&mut buffer[position]);
    }
}
