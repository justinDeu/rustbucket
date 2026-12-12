//! The `scroll` render node's host state (design R11): the offset of each
//! scroll region, keyed by the window or panel that draws it and the node's
//! `id`, like the fields of `win_input`. The wheel moves the offset; Lua
//! reads and sets it through `rb.ui.win.scroll`.
//!
//! Painting clips: the child renders into a buffer of its natural size and
//! the visible band is copied into the frame, so the tree's own layout
//! decides the rows. While that scratch render runs, node hit rects and
//! input cursor cells translate into the region's rect on screen, and one
//! that lands outside it is dropped.

use super::win_input::FieldOwner;
use super::*;
use ratatui::buffer::Cell;
use ratatui::layout::Position;
use std::cell::RefCell;
use std::collections::HashMap;

/// Most scroll regions one window or panel holds.
pub(crate) const MAX_SCROLLS: usize = 64;
/// Node hit rects one window's frame records (nodes with an `id` only).
const MAX_HITS: usize = 1024;

/// One scroll region as the last paint saw it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScrollRegion {
    /// The content row at the top of the viewport.
    pub offset: u16,
    /// The height of the content at the last paint.
    pub content: u16,
    /// The height of the viewport at the last paint.
    pub viewport: u16,
}

impl ScrollRegion {
    /// The largest offset that keeps the last row of the content in view.
    pub fn max_offset(&self) -> u16 {
        self.content.saturating_sub(self.viewport)
    }
}

#[derive(Default)]
struct OwnerScrolls {
    scrolls: HashMap<String, ScrollRegion>,
}

/// The scroll offsets of every window and panel, as `rb.ui.win.scroll`
/// reads them and the wheel moves them.
#[derive(Default)]
pub struct ScrollStore {
    owners: HashMap<FieldOwner, OwnerScrolls>,
}

impl ScrollStore {
    pub(crate) fn region(&self, owner: &FieldOwner, id: &str) -> Option<ScrollRegion> {
        self.owners.get(owner)?.scrolls.get(id).copied()
    }

    pub(crate) fn has(&self, owner: &FieldOwner, id: &str) -> bool {
        self.owners
            .get(owner)
            .is_some_and(|o| o.scrolls.contains_key(id))
    }

    /// `rb.ui.win.scroll` with an offset: create or replace. The value is
    /// clamped once the region has painted; before that it is kept as it
    /// came and the first paint clamps it. False past the region cap.
    pub(crate) fn set(&mut self, owner: FieldOwner, id: &str, offset: u16) -> bool {
        let scrolls = &mut self.owners.entry(owner).or_default().scrolls;
        if let Some(region) = scrolls.get_mut(id) {
            region.offset = offset.min(region.max_offset());
            return true;
        }
        if scrolls.len() >= MAX_SCROLLS {
            return false;
        }
        scrolls.insert(
            id.to_string(),
            ScrollRegion {
                offset,
                ..Default::default()
            },
        );
        true
    }

    /// What a paint saw: seed a new region from the node's `offset`, record
    /// the content and viewport heights, clamp, and answer the offset to
    /// show.
    fn note_paint(
        &mut self,
        owner: &FieldOwner,
        id: &str,
        seed: u16,
        content: u16,
        viewport: u16,
    ) -> u16 {
        let scrolls = &mut self.owners.entry(owner.clone()).or_default().scrolls;
        let region = scrolls
            .entry(id.to_string())
            .or_insert_with(|| ScrollRegion {
                offset: seed,
                content,
                viewport,
            });
        region.content = content;
        region.viewport = viewport;
        region.offset = region.offset.min(region.max_offset());
        region.offset
    }

    /// One wheel notch over a region: `up` moves toward the start of the
    /// content. The new offset, or `None` for a region that never painted.
    pub(crate) fn wheel(&mut self, owner: &FieldOwner, id: &str, up: bool) -> Option<u16> {
        let region = self.owners.get_mut(owner)?.scrolls.get_mut(id)?;
        region.offset = if up {
            region.offset.saturating_sub(WHEEL_STEP)
        } else {
            (region.offset + WHEEL_STEP).min(region.max_offset())
        };
        Some(region.offset)
    }

    /// Forget a closed window's or a removed panel's regions.
    pub(crate) fn drop_owner(&mut self, owner: &FieldOwner) {
        self.owners.remove(owner);
    }
}

/// How many rows one wheel notch moves.
pub(crate) const WHEEL_STEP: u16 = 3;

// ---------------------------------------------------------------------------
// Paint scope
// ---------------------------------------------------------------------------

struct Scope {
    store: std::sync::Arc<std::sync::Mutex<ScrollStore>>,
    owner: FieldOwner,
    /// The node hit rects of this paint, in paint order, when the caller
    /// asked for them.
    hits: Option<Vec<(String, Rect)>>,
}

thread_local! {
    /// The window or panel being painted, so a `scroll` node finds its
    /// offset and a node with an `id` records its rect.
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

/// Paint inside `owner`'s scope: `scroll` nodes resolve their offsets
/// against the store, and, with `record`, every node with an `id` records
/// its rect for the mouse hit test. Returns what `f` returned and the
/// rects.
pub(crate) fn scope<R>(
    store: &std::sync::Arc<std::sync::Mutex<ScrollStore>>,
    owner: FieldOwner,
    record: bool,
    f: impl FnOnce() -> R,
) -> (R, Vec<(String, Rect)>) {
    let previous = SCOPE.with(|slot| {
        slot.borrow_mut().replace(Scope {
            store: store.clone(),
            owner,
            hits: record.then(Vec::new),
        })
    });
    let out = f();
    let hits = SCOPE
        .with(|slot| slot.borrow_mut().take())
        .and_then(|scope| scope.hits)
        .unwrap_or_default();
    if let Some(previous) = previous {
        SCOPE.with(|slot| *slot.borrow_mut() = Some(previous));
    }
    (out, hits)
}

/// Record the rect of a node with an `id`, translated into screen cells
/// when the paint runs inside a scroll region's scratch buffer.
pub(super) fn note_hit(id: &str, area: Rect) {
    SCOPE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(scope) = slot.as_mut() else {
            return;
        };
        let Some(hits) = scope.hits.as_mut() else {
            return;
        };
        // A node the scroll region has scrolled out of view has no rect.
        let Some(area) = SHIFT.with(|shift| match shift.borrow().as_ref() {
            Some(s) => s.shift_rect(area),
            None => Some(area),
        }) else {
            return;
        };
        if hits.len() < MAX_HITS && !area.is_empty() {
            hits.push((id.to_string(), area));
        }
    });
}

// ---------------------------------------------------------------------------
// Scratch-buffer shift
// ---------------------------------------------------------------------------

/// A rect of the current paint translated to the screen, when a scroll
/// region's scratch buffer is being painted into (its content's own
/// coordinates start at zero). `None` when it lands outside the region.
pub(super) fn shifted(rect: Rect) -> Option<Rect> {
    SHIFT.with(|shift| match shift.borrow().as_ref() {
        Some(shift) => shift.shift_rect(rect),
        None => Some(rect),
    })
}

#[derive(Clone, Copy)]
struct PaintShift {
    dx: i32,
    dy: i32,
    /// The scroll region's rect on screen: what a translated rect or cell
    /// must land inside to be one of this paint's.
    viewport: Rect,
}

impl PaintShift {
    fn shift_rect(&self, rect: Rect) -> Option<Rect> {
        let x = rect.x as i32 + self.dx;
        let y = rect.y as i32 + self.dy;
        if x < 0 || y < 0 {
            return None;
        }
        let moved = Rect::new(x as u16, y as u16, rect.width, rect.height);
        let clipped = moved.intersection(self.viewport);
        (!clipped.is_empty()).then_some(clipped)
    }

    fn shift_pos(&self, x: u16, y: u16) -> Option<Position> {
        let x = i32::from(x) + self.dx;
        let y = i32::from(y) + self.dy;
        if x < 0 || y < 0 {
            return None;
        }
        let pos = Position::new(x as u16, y as u16);
        self.viewport.contains(pos).then_some(pos)
    }

    /// A shift inside a paint that already shifts (a scroll inside a
    /// scroll's content): apply this one first, then the outer one, and
    /// keep only what lands inside both viewports.
    fn compose(self, inner: PaintShift) -> PaintShift {
        PaintShift {
            dx: self.dx + inner.dx,
            dy: self.dy + inner.dy,
            viewport: Rect {
                x: (inner.viewport.x as i32 + self.dx).max(0) as u16,
                y: (inner.viewport.y as i32 + self.dy).max(0) as u16,
                width: inner.viewport.width,
                height: inner.viewport.height,
            }
            .intersection(self.viewport),
        }
    }
}

thread_local! {
    /// While a scroll region paints its content into a scratch buffer, the
    /// coordinates its content reports (hit rects, input cursor cells)
    /// translate by this into the region's rect on screen.
    static SHIFT: RefCell<Option<PaintShift>> = const { RefCell::new(None) };
}

/// The screen cell of an input cursor at `(x, y)` of the current scratch
/// buffer, or `None` when it falls outside the scroll region (or no
/// scratch is active, which passes the cell through unchanged).
pub(crate) fn shifted_cell(x: u16, y: u16) -> Option<Position> {
    SHIFT.with(|shift| {
        let shift = shift.borrow();
        shift
            .as_ref()
            .map_or(Some(Position::new(x, y)), |s| s.shift_pos(x, y))
    })
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

/// Paint a `scroll` node: the child renders into a buffer of its natural
/// height and the band from `offset` down is copied into `area`.
pub(super) fn paint(
    node: crate::render_tree::ScrollNode,
    frame: &mut ratatui::Frame,
    area: Rect,
    themes: &ThemeRegistry,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let content = super::render::preferred_height(&node.child, area.width).max(1);
    let offset = resolve(&node, area, content).min(content.saturating_sub(1));
    let full = Rect::new(0, 0, area.width, content);
    // The child paints into a buffer of its own, so what its layout puts
    // above the visible band cannot reach the screen. A float it holds
    // paints into the same buffer, and scrolls with the content.
    let Ok(mut scratch) =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(full.width, full.height))
    else {
        return;
    };
    let shift = PaintShift {
        dx: i32::from(area.x),
        dy: i32::from(area.y) - i32::from(offset),
        viewport: area,
    };
    // A scroll inside this one (or any shift its content reports) composes
    // with this one: the inner coordinates land on screen through both.
    // The band above restores whatever was in force around this paint.
    let previous = SHIFT.with(|slot| {
        let mut slot = slot.borrow_mut();
        let previous = slot.replace(shift);
        if let Some(outer) = previous {
            *slot = Some(outer.compose(shift));
        }
        previous
    });
    let _ = scratch.draw(|frame| {
        let mut floats = Vec::new();
        super::render::render_node_collecting(
            (*node.child).clone(),
            frame,
            full,
            themes,
            &mut floats,
        );
        super::render::draw_floats(frame, full, themes, &mut floats);
    });
    SHIFT.with(|slot| *slot.borrow_mut() = previous);
    let source = scratch.backend().buffer();
    let target = frame.buffer_mut();
    for row in 0..area.height {
        let Some(from) = u16::checked_add(offset, row).filter(|y| *y < content) else {
            break;
        };
        for col in 0..area.width {
            // Cells the child never painted stay as the frame has them, so
            // the window's own fill shows under short content.
            let cell = &source[(col, from)];
            if *cell != Cell::EMPTY
                && let Some(dst) = target.cell_mut(Position::new(area.x + col, area.y + row))
            {
                *dst = cell.clone();
            }
        }
    }
}

/// The offset a paint shows: the store's, seeded from the node's own when
/// the region is new; the node's, clamped, when no scope is active (a
/// node with no `id` never has store state).
fn resolve(node: &crate::render_tree::ScrollNode, area: Rect, content: u16) -> u16 {
    let clamp = |offset: u16| offset.min(content.saturating_sub(area.height));
    let Some(id) = node.id.as_deref() else {
        return clamp(node.offset);
    };
    SCOPE.with(|slot| {
        let slot = slot.borrow();
        let Some(scope) = slot.as_ref() else {
            return clamp(node.offset);
        };
        match scope.store.lock() {
            Ok(mut store) => store.note_paint(&scope.owner, id, node.offset, content, area.height),
            Err(_) => clamp(node.offset),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_tree::{
        InputNode, RenderNode, ScrollNode, StackConstraint, StackNode, TextNode,
    };

    fn text(id: Option<&str>, body: &str) -> RenderNode {
        RenderNode::Text(TextNode {
            fg: None,
            bg: None,
            id: id.map(str::to_string),
            text: body.to_string(),
            style: None,
            min_width: None,
            caret: false,
        })
    }

    /// A scroll of ten text rows, the fifth carrying an id for the hit test.
    fn ten_rows() -> RenderNode {
        RenderNode::VStack(StackNode {
            id: None,
            children: (0..10)
                .map(|row| {
                    if row == 4 {
                        text(Some("mark"), "row4")
                    } else {
                        text(None, "row")
                    }
                })
                .collect(),
            gap: 0,
            constraints: Vec::new(),
        })
    }

    /// An outer scroll over a vstack of an inner scroll (six rows of the ten,
    /// offset 3) and, after it, an input and a text row: the nodes that paint
    /// after the inner scroll are the ones a leaked shift would move.
    fn nested() -> RenderNode {
        RenderNode::Scroll(ScrollNode {
            id: Some("outer".into()),
            offset: 0,
            child: Box::new(RenderNode::VStack(StackNode {
                id: None,
                children: vec![
                    RenderNode::Scroll(ScrollNode {
                        id: Some("inner".into()),
                        offset: 3,
                        child: Box::new(ten_rows()),
                    }),
                    RenderNode::Input(InputNode {
                        id: Some("box".into()),
                        default: None,
                        prompt: Some("> ".into()),
                        placeholder: None,
                        multiline: false,
                        min_height: crate::render_tree::default_input_min_height(),
                        max_height: crate::render_tree::default_input_max_height(),
                        focus: true,
                        history: None,
                        secret: false,
                        max_bytes: crate::render_tree::default_input_max_bytes(),
                        style: None,
                        prompt_style: None,
                        placeholder_style: None,
                    }),
                    text(Some("after"), "after"),
                ],
                gap: 0,
                constraints: vec![
                    StackConstraint::Fixed(6),
                    StackConstraint::Fixed(1),
                    StackConstraint::Fixed(1),
                ],
            })),
        })
    }

    /// Paint `node` the way a window's frame does, into `(2, 3, 40, 10)` of
    /// a 44x14 screen: the scroll scope records hit rects and the input
    /// scope reports the cursor cell of the focused field.
    fn frame(
        node: RenderNode,
        scrolls: &std::sync::Arc<std::sync::Mutex<ScrollStore>>,
    ) -> (Option<ratatui::layout::Position>, Vec<(String, Rect)>) {
        let themes = ThemeRegistry::default();
        let inputs = std::sync::Arc::new(std::sync::Mutex::new(
            super::win_input::InputStore::default(),
        ));
        let owner = FieldOwner::Panel("panel".into());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(44, 14)).unwrap();
        let area = Rect::new(2, 3, 40, 10);
        let mut painted = None;
        terminal
            .draw(|frame| {
                painted = Some(scope(scrolls, owner.clone(), true, || {
                    super::win_input::paint_scope(&inputs, owner.clone(), || {
                        let mut floats = Vec::new();
                        super::render::render_node_collecting(
                            node.clone(),
                            frame,
                            area,
                            &themes,
                            &mut floats,
                        );
                        super::render::draw_floats(frame, area, &themes, &mut floats);
                    })
                }));
            })
            .unwrap();
        let (((), cursor), hits) = painted.expect("the frame painted");
        (cursor, hits)
    }

    /// Ten one-row lines, the seventh ending in a field's caret.
    fn caret_rows() -> RenderNode {
        let span = |text: &str, caret: bool| TextNode {
            fg: None,
            bg: None,
            id: None,
            text: text.to_string(),
            style: None,
            min_width: None,
            caret,
        };
        RenderNode::VStack(StackNode {
            id: None,
            children: (0..10)
                .map(|row| {
                    let mut spans = vec![span(&format!("row{row} "), false)];
                    if row == 6 {
                        spans.push(span("\u{258f}", true));
                    }
                    RenderNode::Line(crate::render_tree::LineNode {
                        id: None,
                        spans,
                        style: None,
                        align: Default::default(),
                        fill: None,
                    })
                })
                .collect(),
            gap: 0,
            constraints: Vec::new(),
        })
    }

    /// The caret cell a scroll of `caret_rows` at `offset` reports, in a
    /// four-row region at (2, 3).
    fn scrolled_caret(offset: u16) -> Option<Position> {
        let themes = ThemeRegistry::default();
        let node = RenderNode::Scroll(ScrollNode {
            id: None,
            offset,
            child: Box::new(caret_rows()),
        });
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 12)).unwrap();
        let mut caret = None;
        terminal
            .draw(|frame| {
                let area = Rect::new(2, 3, 20, 4);
                caret = super::super::render::caret_scope(|| {
                    super::super::render::render_node_into_styled(node, frame, area, &themes)
                })
                .1;
            })
            .unwrap();
        caret
    }

    /// Regression: a caret inside a `scroll` node reported its cell in the
    /// node's scratch buffer, not on screen.
    #[test]
    fn a_caret_in_a_scroll_lands_where_the_band_copies_it() {
        // Row 6 of the content at offset 4 is the region's third row; "row6 "
        // takes five cells before the caret.
        assert_eq!(scrolled_caret(4), Some(Position::new(2 + 5, 3 + 2)));
        assert_eq!(scrolled_caret(0), None, "row 6 is below the band");
        assert_eq!(scrolled_caret(6), Some(Position::new(7, 3)));
    }

    fn hit_of(hits: &[(String, Rect)], id: &str) -> Rect {
        let found = hits
            .iter()
            .filter(|(hit, _)| hit == id)
            .map(|(_, rect)| *rect)
            .collect::<Vec<_>>();
        assert_eq!(found.len(), 1, "one hit rect for {id}: {hits:?}");
        found[0]
    }

    #[test]
    fn a_nested_scroll_composes_its_shift_and_restores_the_outer_one() {
        let scrolls = std::sync::Arc::new(std::sync::Mutex::new(ScrollStore::default()));
        let (cursor, hits) = frame(nested(), &scrolls);
        // The outer scroll fills the whole rect, unshifted at the top level.
        assert_eq!(hit_of(&hits, "outer"), Rect::new(2, 3, 40, 10));
        // The inner scroll's own rect: its place in the outer's content,
        // translated by the outer shift alone.
        assert_eq!(hit_of(&hits, "inner"), Rect::new(2, 3, 40, 6));
        // The marked row sits at inner-scratch row 4; with the inner offset 3
        // it is the second row of the inner viewport, which starts at the
        // screen row the outer rect does. It is translated by both shifts.
        assert_eq!(hit_of(&hits, "mark"), Rect::new(2, 4, 40, 1));
        // The input and the row after it paint inside the outer's scratch,
        // after the inner scroll is done: only the outer shift moves them,
        // so a leaked composed shift would land them both wrong.
        assert_eq!(hit_of(&hits, "box"), Rect::new(2, 9, 40, 1));
        assert_eq!(hit_of(&hits, "after"), Rect::new(2, 10, 40, 1));
        // The input's cursor: prompt two cells wide, no text, so the cell
        // right after the prompt of the box's row.
        assert_eq!(
            cursor,
            Some(ratatui::layout::Position::new(4, 9)),
            "the cursor goes through the outer shift alone"
        );
        // The top-level paint leaves no shift behind for the next frame.
        SHIFT.with(|slot| assert!(slot.borrow().is_none()));
        // Both regions landed in the store with their offsets.
        let owner = FieldOwner::Panel("panel".into());
        let scrolls = scrolls.lock().unwrap();
        assert_eq!(
            scrolls.region(&owner, "outer"),
            Some(ScrollRegion {
                offset: 0,
                content: 12,
                viewport: 10,
            })
        );
        assert_eq!(
            scrolls.region(&owner, "inner"),
            Some(ScrollRegion {
                offset: 3,
                content: 10,
                viewport: 6,
            })
        );
    }
}
