//! Opt-in, scoped draw instrumentation. No buffers or session data are retained
//! by the ordinary runtime. A future authorized endpoint can use this same seam.
//!
//! The second seam here is the **inspection grid** of `/inspect`: while the
//! runtime inspects, the painter records, for every cell it paints, the
//! style names and the `src` of the hook that drew them. The frame's entry
//! point opens the recording and takes the grid when the frame is done, so
//! an ordinary frame never allocates one.
use crate::terminal::CursorStyle;
use ratatui::{
    Frame,
    layout::{Position, Rect},
};
use rb_ipc::ui_inspection::{UiCursor, UiRegion};
use std::cell::RefCell;

#[derive(Default)]
pub(super) struct DrawObservation {
    pub regions: Vec<UiRegion>,
    pub cursor: Option<UiCursor>,
}
thread_local! {
    static OBSERVATION: RefCell<Option<DrawObservation>> = const { RefCell::new(None) };
    /// The cursor style the frame being drawn asked for: whatever the
    /// cursor the frame settled on named. Reset at each frame's start, so a
    /// frame that places no cursor hands the terminal's own default back.
    static FRAME_STYLE: RefCell<Option<CursorStyle>> = const { RefCell::new(None) };
}

pub(super) fn observe<T>(draw: impl FnOnce() -> T) -> (T, DrawObservation) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            OBSERVATION.with(|slot| *slot.borrow_mut() = None);
        }
    }
    OBSERVATION.with(|slot| {
        assert!(slot.borrow().is_none(), "nested frame inspection");
        *slot.borrow_mut() = Some(DrawObservation::default());
    });
    let _reset = Reset;
    let result = draw();
    let observation = OBSERVATION.with(|slot| slot.borrow_mut().take().unwrap());
    (result, observation)
}

pub(super) fn region(kind: &str, id: &str, rect: Rect) {
    OBSERVATION.with(|slot| {
        if let Some(observation) = slot.borrow_mut().as_mut()
            && observation.regions.len() < 256
        {
            observation.regions.push(UiRegion {
                kind: kind.into(),
                id: id.chars().take(128).collect(),
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
            });
        }
    });
}

/// Who may own the frame's terminal cursor: the card or question that
/// holds the keys, or the screen beneath them (the input, a panel's or a
/// window's field, a picker's query).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CursorOwner {
    Screen,
    Approval,
    Question,
}

thread_local! {
    /// The frame's cursor proposals, the last of each owner winning.
    static PROPOSED: RefCell<Vec<(CursorOwner, Position, Option<CursorStyle>)>> =
        const { RefCell::new(Vec::new()) };
}

/// Propose the terminal cursor and a shape for `owner`. `style = None`
/// leaves the terminal's own default in place (a window or panel field
/// keeps its own, as before). Nothing is placed yet: the frame's end hands
/// the cursor to the one owner that holds the keys ([`settle_cursor`]),
/// and among its proposals the last wins, so the layers that draw on top
/// (an overlay's picker) name their style after the input's.
pub(super) fn cursor(owner: CursorOwner, position: Position, style: Option<CursorStyle>) {
    PROPOSED.with(|slot| slot.borrow_mut().push((owner, position, style)));
}

/// End a frame: place the cursor `holder` proposed last, or none, which
/// hides it. One owner per frame, whatever the layers drew in between: a
/// question over an approval being typed keeps the cursor off the hidden
/// reason, and a picker under a question keeps its own.
pub(super) fn settle_cursor(frame: &mut Frame, holder: CursorOwner) {
    let chosen = PROPOSED.with(|slot| {
        std::mem::take(&mut *slot.borrow_mut())
            .into_iter()
            .rev()
            .find(|(owner, ..)| *owner == holder)
    });
    let Some((_, position, style)) = chosen else {
        return;
    };
    OBSERVATION.with(|slot| {
        if let Some(observation) = slot.borrow_mut().as_mut() {
            observation.cursor = Some(UiCursor {
                x: position.x,
                y: position.y,
                shape: style.map(|style| style.shape.name().to_string()),
            });
        }
    });
    FRAME_STYLE.with(|slot| *slot.borrow_mut() = style);
    frame.set_cursor_position(position);
}

/// Start a frame: the cursor of the frame before this one is gone.
pub(super) fn begin_frame() {
    FRAME_STYLE.with(|slot| *slot.borrow_mut() = None);
    PROPOSED.with(|slot| slot.borrow_mut().clear());
}

/// The cursor style the frame being drawn asked for, for the draw loop to
/// send after the frame (the draw itself never writes to the terminal).
pub(super) fn frame_cursor_style() -> Option<CursorStyle> {
    FRAME_STYLE.with(|slot| *slot.borrow())
}

// ---------------------------------------------------------------------------
// The inspection grid
// ---------------------------------------------------------------------------

/// One paint that reached a cell: the style name the painter resolved, and
/// the `src` of the hook whose node painted it, when a hook did. A plain
/// paint by the host carries neither.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CellPaint {
    pub src: Option<String>,
    pub style: Option<String>,
    /// The `fg` / `bg` words a text node set over its style.
    pub fg: Option<String>,
    pub bg: Option<String>,
}

/// What one inspected frame painted, cell by cell: each cell's paints in
/// paint order, the deepest (drawn first) first. Built only while the
/// runtime inspects; the frame entry point takes it when the frame is done.
#[derive(Clone, Debug)]
pub(crate) struct StyleGrid {
    width: u16,
    height: u16,
    cells: Vec<Vec<CellPaint>>,
}

impl StyleGrid {
    /// The paints of one cell, in paint order, its topmost paint last.
    pub fn at(&self, x: u16, y: u16) -> &[CellPaint] {
        if x >= self.width || y >= self.height {
            return &[];
        }
        self.cells
            .get(usize::from(y) * usize::from(self.width) + usize::from(x))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    #[cfg(test)]
    pub fn width(&self) -> u16 {
        self.width
    }
}

/// The most paints one cell keeps. A cell the chrome fills and a stack of
/// nodes repaints stays far under this; the cap bounds a pathological tree.
const MAX_CELL_PAINTS: usize = 16;

struct GridRecording {
    grid: StyleGrid,
    /// The `src` of the tagged nodes being painted, innermost last. A paint
    /// below the top of the stack is still theirs: a hook's node is the
    /// whole subtree it returned.
    src: Vec<String>,
}

thread_local! {
    static GRID: RefCell<Option<GridRecording>> = const { RefCell::new(None) };
    /// How many grids the thread has built, for the test that pins an
    /// ordinary frame at none.
    #[cfg(test)]
    static RECORD_PATH_ENTERED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static GRIDS_BUILT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Open the frame's recording. Called only for a frame drawn while the
/// runtime inspects; every other frame's paints fall straight through the
/// `Option` below.
pub(super) fn begin_grid(width: u16, height: u16) {
    GRID.with(|slot| {
        *slot.borrow_mut() = Some(GridRecording {
            grid: StyleGrid {
                width,
                height,
                cells: vec![Vec::new(); usize::from(width) * usize::from(height)],
            },
            src: Vec::new(),
        });
    });
    #[cfg(test)]
    GRIDS_BUILT.with(|count| count.set(count.get() + 1));
}

/// Take the frame's grid, if the frame recorded one.
pub(super) fn end_grid() -> Option<StyleGrid> {
    GRID.with(|slot| slot.borrow_mut().take().map(|rec| rec.grid))
}

/// How many grids were built on this thread.
#[cfg(test)]
pub(super) fn grids_built() -> u64 {
    GRIDS_BUILT.with(|count| count.get())
}

/// Whether the frame being drawn records a grid. The painter's recording
/// helpers that cost work of their own check this first.
pub(super) fn recording() -> bool {
    GRID.with(|slot| slot.borrow().is_some())
}

/// Called by each recording-only loop of the painter as it starts, so a test
/// can prove an ordinary frame never enters one.
#[inline]
pub(super) fn note_record_path() {
    #[cfg(test)]
    RECORD_PATH_ENTERED.with(|count| count.set(count.get() + 1));
}

/// How many times a recording-only path ran on this thread.
#[cfg(test)]
pub(super) fn record_path_entered() -> u64 {
    RECORD_PATH_ENTERED.with(|count| count.get())
}

/// The `src` of the tagged subtree being painted, while recording.
pub(super) fn current_src() -> Option<String> {
    GRID.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|recording| recording.src.last().cloned())
    })
}

/// Enter a tagged node's subtree: every paint below is its `src`'s.
pub(super) fn push_src(src: &str) {
    GRID.with(|slot| {
        if let Some(recording) = slot.borrow_mut().as_mut() {
            recording.src.push(src.to_string());
        }
    });
}

/// Leave a tagged node's subtree.
pub(super) fn pop_src() {
    GRID.with(|slot| {
        if let Some(recording) = slot.borrow_mut().as_mut() {
            recording.src.pop();
        }
    });
}

/// Record a paint of `area` in `style`: the style name the painter is about
/// to resolve, and the `src` of the tagged subtree being painted, when there
/// is one. A paint with neither names nothing and is not recorded. A paint
/// inside a scroll region's scratch buffer lands where the region shows it.
pub(super) fn styled(style: Option<&str>, area: Rect) {
    styled_with(style, None, None, area);
}

/// [`styled`] with the `fg` / `bg` words a text node put over its style.
pub(super) fn styled_with(style: Option<&str>, fg: Option<&str>, bg: Option<&str>, area: Rect) {
    GRID.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(recording) = guard.as_mut() else {
            return;
        };
        let Some(area) = super::scroll::shifted(area) else {
            return;
        };
        let src = recording.src.last().cloned();
        if src.is_none() && style.is_none() && fg.is_none() && bg.is_none() {
            return;
        }
        let paint = CellPaint {
            src,
            style: style.map(str::to_string),
            fg: fg.map(str::to_string),
            bg: bg.map(str::to_string),
        };
        fill(&mut recording.grid, &paint, area);
    });
}

/// Record a paint of one row's run of cells, `width` wide from `x`: a line
/// span, which paints its cells and not the line's whole area.
pub(super) fn styled_span(style: Option<&str>, row: u16, x: u16, width: u16) {
    styled_span_with(style, None, None, row, x, width);
}

/// [`styled_span`] with the `fg` / `bg` words of the span.
pub(super) fn styled_span_with(
    style: Option<&str>,
    fg: Option<&str>,
    bg: Option<&str>,
    row: u16,
    x: u16,
    width: u16,
) {
    styled_with(
        style,
        fg,
        bg,
        Rect {
            x,
            y: row,
            width,
            height: 1,
        },
    );
}

fn fill(grid: &mut StyleGrid, paint: &CellPaint, area: Rect) {
    if grid.width == 0 || grid.height == 0 {
        return;
    }
    let x0 = area.x.min(grid.width);
    let y0 = area.y.min(grid.height);
    let x1 = area.right().min(grid.width);
    let y1 = area.bottom().min(grid.height);
    for y in y0..y1 {
        for x in x0..x1 {
            let cell = &mut grid.cells[usize::from(y) * usize::from(grid.width) + usize::from(x)];
            if cell.len() < MAX_CELL_PAINTS {
                cell.push(paint.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect::new(x, y, w, h)
    }

    #[test]
    fn a_grid_records_paints_per_cell_in_order_and_caps_them() {
        begin_grid(4, 2);
        styled(Some("ui.card"), rect(0, 0, 4, 2));
        push_src("demo.card[shell] (plugin:demo)");
        styled(Some("ui.card.title"), rect(0, 0, 2, 1));
        pop_src();
        let grid = end_grid().expect("the grid");
        assert_eq!(grid.width(), 4);
        assert_eq!(grid.at(0, 0).len(), 2);
        assert_eq!(
            grid.at(0, 0)[1],
            CellPaint {
                src: Some("demo.card[shell] (plugin:demo)".into()),
                style: Some("ui.card.title".into()),
                fg: None,
                bg: None,
            }
        );
        // Outside the tagged subtree the paint is the host's.
        assert_eq!(grid.at(3, 1).len(), 1);
        assert_eq!(grid.at(3, 1)[0].src, None);
        // Out of bounds reads nothing, not a panic.
        assert!(grid.at(9, 9).is_empty());
        assert!(end_grid().is_none());
    }

    #[test]
    fn paints_without_a_style_or_a_src_record_nothing() {
        begin_grid(2, 1);
        styled(None, rect(0, 0, 2, 1));
        let grid = end_grid().expect("the grid");
        assert!(grid.at(0, 0).is_empty());
    }

    #[test]
    fn more_paints_than_the_cap_keep_the_first_and_stop() {
        begin_grid(1, 1);
        for at in 0..MAX_CELL_PAINTS + 4 {
            styled(Some(&format!("s{at}")), rect(0, 0, 1, 1));
        }
        let grid = end_grid().expect("the grid");
        assert_eq!(grid.at(0, 0).len(), MAX_CELL_PAINTS);
        assert_eq!(
            grid.at(0, 0).last().and_then(|p| p.style.as_deref()),
            Some("s15")
        );
    }

    #[test]
    fn recording_outside_a_frame_is_a_no_op() {
        let before = grids_built();
        styled(Some("ui.card"), rect(0, 0, 8, 8));
        push_src("x");
        pop_src();
        assert!(end_grid().is_none());
        assert_eq!(grids_built(), before);
    }
}
