//! The paint side of the `picker_query`, `picker_list` and `picker_preview`
//! render nodes, and the list rows the native picker box paints.
//!
//! A picker opened with `render = "nodes"` draws no box of its own. Its
//! state stays where it always was (`PickerState`): matching, query editing
//! and selection are the runtime's, so ten thousand entries filter in Rust
//! however they are shown. Each frame [`TuiRuntime::picker_views`]
//! (`lua_ui.rs`) copies one cheap view of every nodes-mode picker — the
//! item lists behind the `Arc`s they already live behind — into a
//! thread-local scope installed around the frame, the way an `input` node
//! reads its field through `win_input`'s scope. The node painters read the
//! view sized to whatever rect the node landed in.
//!
//! Painting also records what the frame discovered: which window painted a
//! picker's nodes (its keys then go to the picker while that window has
//! focus, `Windows::hosted_picker`) and which pickers showed a preview node
//! (those previews stay fresh).

use super::lua_ui::Shown;
use super::overlay::{OverlayStyles, bar, pad_to};
use super::render::DeferredFloat;
use crate::lua::{PickerAlign, PickerColumn, PickerItem};
use crate::render_tree::{PickerNode, RenderNode};
use crate::theme::ThemeRegistry;
use crate::win_geometry::WinId;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// One picker's paint state for a frame: a cheap copy of a `PickerState`.
/// The item lists are the `Arc`s the state holds, so a frame with a
/// ten-thousand-entry picker clones no items.
#[derive(Clone)]
pub(crate) struct PickerView {
    pub(crate) id: String,
    query: String,
    selected: usize,
    multi: bool,
    marked: BTreeSet<usize>,
    items: Arc<Vec<PickerItem>>,
    shown: Arc<Vec<Shown>>,
    /// The rows the list wants when nothing constrains it (the picker's
    /// `max_height`, or the compact default).
    rows_cap: usize,
    show_icons: bool,
    show_details: bool,
    query_prefix: Option<String>,
    error: Option<String>,
    styles: OverlayStyles,
    preview: Option<PreviewView>,
    /// The picker's column names (`rb.opt.ui.picker.columns[id]`), so a
    /// column with no style of its own can fall back to
    /// `ui.picker.col.<name>` by position.
    columns: Arc<Vec<String>>,
    /// Whether the list draws its scrollbar (`rb.opt.ui.picker.scrollbar`).
    scrollbar: bool,
    /// The glyphs every scrollbar shares (`rb.opt.ui.scrollbar`).
    glyphs: crate::lua::ScrollbarOptions,
}

/// What a picker's cached preview holds for this frame.
#[derive(Clone)]
pub(crate) enum PreviewView {
    Node(Arc<RenderNode>),
    Error(String),
}

impl PickerView {
    fn rows(&self) -> PickerRows<'_> {
        PickerRows {
            items: &self.items,
            shown: &self.shown,
            marked: &self.marked,
            selected: self.selected.min(self.shown.len().saturating_sub(1)),
            multi: self.multi,
            show_icons: self.show_icons,
            show_details: self.show_details,
            columns: &self.columns,
        }
    }
}

// ---- the shared list rows ----------------------------------------------

/// The entries of one picker as rows: what both the native box and a
/// `picker_list` node paint, so the two draw the same lines.
pub(super) struct PickerRows<'a> {
    pub items: &'a [PickerItem],
    pub shown: &'a [Shown],
    pub marked: &'a BTreeSet<usize>,
    /// A position in `shown`, already clamped.
    pub selected: usize,
    pub multi: bool,
    pub show_icons: bool,
    pub show_details: bool,
    /// The picker's column names, by position: a column with no style of
    /// its own draws in `ui.picker.col.<name>` when the theme defines the
    /// group. Empty for a picker the option does not name.
    pub columns: &'a [String],
}

/// A row of a picker with headings: a heading, or an entry by its place in
/// `shown`.
#[derive(Clone, Copy)]
enum Slot<'a> {
    Heading(&'a str),
    Entry(usize),
}

impl PickerRows<'_> {
    /// Where the list's window sits: the slots it holds (headings between
    /// the entries, while the query is empty and the list is in the order it
    /// was given), how many there are, and which of them the rect of
    /// `rows` rows shows. The scrollbar asks the same question.
    fn visible(&self, query: &str, rows: usize) -> (Option<Vec<Slot<'_>>>, usize, usize) {
        let sectioned = query.is_empty()
            && self
                .shown
                .iter()
                .any(|s| self.items[s.index].section.is_some());
        let slots: Option<Vec<Slot>> = sectioned.then(|| {
            let mut slots = Vec::with_capacity(self.shown.len() + 8);
            let mut last: Option<&str> = None;
            for (pos, shown) in self.shown.iter().enumerate() {
                let section = self.items[shown.index].section.as_deref();
                if section != last {
                    if let Some(heading) = section {
                        slots.push(Slot::Heading(heading));
                    }
                    last = section;
                }
                slots.push(Slot::Entry(pos));
            }
            slots
        });
        let (total, selected_slot) = match &slots {
            Some(slots) => (
                slots.len(),
                slots
                    .iter()
                    .position(|s| matches!(s, Slot::Entry(pos) if *pos == self.selected))
                    .unwrap_or(0),
            ),
            None => (self.shown.len(), self.selected),
        };
        let (start, end) = super::TuiRuntime::scroll_window(selected_slot, total, rows);
        (slots, total, start.min(end))
    }

    /// How many slots the list holds and which of them a window of `rows`
    /// rows shows first: what the scrollbar needs.
    pub(super) fn window(&self, query: &str, rows: usize) -> (usize, usize) {
        let (_, total, start) = self.visible(query, rows);
        (total, start)
    }

    /// The list body of a picker as one paragraph: the failure of its
    /// `items` call, the empty message, or the visible slice of entries
    /// with the selection kept in view. `rows` is the height of the rect
    /// the body lands in, `width` its width.
    pub(super) fn body(
        &self,
        query: &str,
        error: Option<&str>,
        rows: usize,
        width: u16,
        styles: &OverlayStyles,
        themes: &ThemeRegistry,
    ) -> ratatui::widgets::Paragraph<'static> {
        use ratatui::text::{Line, Span};
        use ratatui::widgets::{Paragraph, Wrap};

        if let Some(message) = error {
            return Paragraph::new(message.to_string())
                .style(styles.err)
                .wrap(Wrap { trim: true });
        }
        if self.shown.is_empty() {
            return Paragraph::new("No matches.").style(styles.dim);
        }
        let (slots, total, start) = self.visible(query, rows);
        let lines: Vec<Line> = (start..total.min(start + rows))
            .map(|slot| match slots.as_ref().map(|s| s[slot]) {
                Some(Slot::Heading(heading)) => Line::from(Span::styled(
                    format!(" {heading}"),
                    styles.section.add_modifier(Modifier::BOLD),
                )),
                Some(Slot::Entry(pos)) => self.entry_line(pos, width, styles, themes),
                None => self.entry_line(slot, width, styles, themes),
            })
            .collect();
        Paragraph::new(lines)
    }

    /// The rows the list wants, headings included: what it asks for when
    /// nothing constrains its height.
    pub(super) fn slot_count(&self, query: &str) -> usize {
        let sectioned = query.is_empty()
            && self
                .shown
                .iter()
                .any(|s| self.items[s.index].section.is_some());
        if !sectioned {
            return self.shown.len();
        }
        let mut total = self.shown.len();
        let mut last: Option<&str> = None;
        for shown in self.shown {
            let section = self.items[shown.index].section.as_deref();
            if section != last && section.is_some() {
                total += 1;
            }
            last = section;
        }
        total
    }

    /// Entry `pos` of `shown` as one full-width row: the selection mark and
    /// the multi mark, the icon, then either the label with its matched
    /// characters styled, the detail and the right-aligned hint — or, when
    /// the item carries columns, the columns in their widths with the hint
    /// still at the right edge.
    fn entry_line(
        &self,
        pos: usize,
        width: u16,
        styles: &OverlayStyles,
        themes: &ThemeRegistry,
    ) -> ratatui::text::Line<'static> {
        use ratatui::text::Span;
        use unicode_width::UnicodeWidthStr;

        let shown = &self.shown[pos];
        let item = &self.items[shown.index];
        let is_selected = pos == self.selected;
        let base = if is_selected {
            styles.selected
        } else {
            styles.item
        };
        let mut lead = String::new();
        lead.push_str(if is_selected { "\u{203a} " } else { "  " });
        if self.multi {
            lead.push_str(if self.marked.contains(&shown.index) {
                "[x] "
            } else {
                "[ ] "
            });
        }
        if let Some(icon) = item.icon.as_ref().filter(|_| self.show_icons) {
            lead.push_str(icon);
            lead.push(' ');
        }
        let mut spans = vec![Span::styled(lead.clone(), base)];
        let columns = item.columns.as_deref().unwrap_or_default();
        if columns.is_empty() {
            let room = (width as usize).saturating_sub(lead.width());
            let label = crate::text::ellipsize(&item.label, room);
            let cut = label != item.label;
            // An item that names a highlight group paints its label as that
            // group (the `/highlight` picker), the matched characters on top.
            let own = item
                .style
                .as_deref()
                .map(|name| themes.to_ratatui_style(name));
            for (i, ch) in label.chars().enumerate() {
                let style = if !cut && shown.positions.contains(&i) {
                    styles.matched
                } else {
                    own.unwrap_or_default()
                };
                spans.push(Span::styled(ch.to_string(), style));
            }
            if let Some(detail) = item.detail.as_ref().filter(|_| self.show_details) {
                let used = lead.width() + label.width();
                let hint_room = item.hint.as_ref().map_or(0, |h| h.width() + 2);
                let left = (width as usize).saturating_sub(used + 2 + hint_room);
                if left > 3 {
                    let detail: String = detail
                        .chars()
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .collect();
                    spans.push(Span::styled(
                        format!("  {}", crate::text::ellipsize(&detail, left)),
                        if is_selected { base } else { styles.dim },
                    ));
                }
            }
        } else {
            // The hint keeps its place at the right edge whatever the row
            // holds; the columns share what is left of the line.
            let hint_room = item.hint.as_ref().map_or(0, |h| h.width() + 2);
            let room = (width as usize)
                .saturating_sub(lead.width() + hint_room + columns.len().saturating_sub(1));
            let widths = column_widths(columns, room);
            for (at, column) in columns.iter().enumerate() {
                if at > 0 {
                    spans.push(Span::styled(" ", base));
                }
                let cell = widths[at];
                if cell == 0 {
                    continue;
                }
                let style = self.column_style(column, at, base, themes);
                // The match was made against the label: its highlights land
                // on the column that shows the label, or on the stretch of it
                // the column says it shows (`label_from`).
                let from = column
                    .label_from
                    .map(usize::from)
                    .or((at == 0 && column.text == item.label).then_some(0));
                if let Some(from) = from {
                    let cut = cell < column.text.width();
                    let text = crate::text::ellipsize(&column.text, cell);
                    let pad = cell.saturating_sub(text.width());
                    for (i, ch) in text.chars().enumerate() {
                        spans.push(Span::styled(
                            ch.to_string(),
                            if !cut && shown.positions.contains(&(from + i)) {
                                styles.matched
                            } else {
                                style
                            },
                        ));
                    }
                    if pad > 0 {
                        spans.push(Span::styled(" ".repeat(pad), style));
                    }
                } else {
                    let text = crate::text::ellipsize(&column.text, cell);
                    spans.push(Span::styled(align(&text, cell, column.align), style));
                }
            }
        }
        if let Some(hint) = item.hint.as_ref() {
            let used: usize = spans.iter().map(|s| s.content.width()).sum();
            let hint_width = hint.width();
            if used + hint_width + 1 < width as usize {
                spans.push(Span::raw(" ".repeat(width as usize - used - hint_width)));
                spans.push(Span::styled(
                    hint.clone(),
                    if is_selected { base } else { styles.dim },
                ));
            }
        }
        bar(spans, base, width)
    }

    /// The style of one column: the group it names, then the theme's
    /// `ui.picker.col.<name>` for its name in this picker's column list,
    /// then the row's base.
    fn column_style(
        &self,
        column: &PickerColumn,
        at: usize,
        base: ratatui::style::Style,
        themes: &ThemeRegistry,
    ) -> ratatui::style::Style {
        if let Some(name) = column.style.as_deref() {
            return themes.to_ratatui_style(name);
        }
        if let Some(name) = self.columns.get(at) {
            let group = format!("ui.picker.col.{name}");
            if themes.defines(&group) {
                return themes.to_ratatui_style(&group);
            }
        }
        base
    }
}

/// The widths of one row's columns in `room` cells: a declared width
/// honored, a column without one sized to its text, and the last of those
/// taking everything that is left. The list never overruns the room: a
/// width that no longer fits is cut, and what comes after it gets nothing.
fn column_widths(columns: &[PickerColumn], room: usize) -> Vec<usize> {
    use unicode_width::UnicodeWidthStr;

    let mut widths = Vec::with_capacity(columns.len());
    let mut left = room;
    let last_flex = columns
        .iter()
        .rposition(|column| column.width.is_none())
        .unwrap_or(usize::MAX);
    for (at, column) in columns.iter().enumerate() {
        if left == 0 {
            widths.push(0);
            continue;
        }
        // One cell of room goes to the gap the caller already reserved.
        let cell = match column.width {
            Some(width) => (width as usize).min(left),
            None if at == last_flex => left,
            None => column.text.width().min(left),
        };
        widths.push(cell);
        left -= cell;
    }
    widths
}

/// `text` in `width` cells, padded to its alignment.
fn align(text: &str, width: usize, align: PickerAlign) -> String {
    use unicode_width::UnicodeWidthStr;

    let pad = width.saturating_sub(text.width());
    match align {
        PickerAlign::Left => format!("{text}{}", " ".repeat(pad)),
        PickerAlign::Right => format!("{}{text}", " ".repeat(pad)),
        PickerAlign::Center => {
            let head = pad / 2;
            format!("{}{text}{}", " ".repeat(head), " ".repeat(pad - head))
        }
    }
}

// ---- the frame views ---------------------------------------------------

/// One frame's views of the `render = "nodes"` pickers: what the
/// `picker_query`, `picker_list` and `picker_preview` render nodes paint.
/// A native picker paints its own box and makes no view.
pub(super) fn views(runtime: &super::TuiRuntime) -> Vec<PickerView> {
    use super::lua_ui::COMPACT_PICKER_ROWS;

    runtime
        .lua_ui
        .overlays
        .iter()
        .filter(|picker| picker.spec.render == crate::lua::PickerRender::Nodes)
        .map(|picker| {
            let policy = picker
                .spec
                .presentation
                .clone()
                .unwrap_or_else(|| runtime.lua.picker_presentation());
            let options = runtime.picker_options();
            PickerView {
                id: picker.spec.id.clone(),
                query: picker.query.clone(),
                selected: picker.selected,
                multi: picker.spec.multi,
                marked: picker.marked.clone(),
                items: Arc::clone(&picker.items),
                shown: Arc::clone(&picker.shown),
                rows_cap: picker.spec.max_height.unwrap_or(COMPACT_PICKER_ROWS) as usize,
                show_icons: policy.show_icons,
                show_details: policy.show_details,
                query_prefix: Some(runtime.picker_prompt(&policy, &picker.spec.id)),
                error: picker.error.clone(),
                styles: runtime.picker_styles(&policy),
                columns: Arc::new(
                    options
                        .columns
                        .get(&picker.spec.id)
                        .cloned()
                        .unwrap_or_default(),
                ),
                scrollbar: options.scrollbar,
                glyphs: runtime.scrollbar_options(),
                preview: picker.preview.as_ref().map(|cache| match &cache.node {
                    Ok(node) => PreviewView::Node(Arc::clone(node)),
                    Err(e) => PreviewView::Error(e.clone()),
                }),
            }
        })
        .collect()
}

// ---- the frame scope ---------------------------------------------------

/// What the frame's picker nodes see and record. Set for the duration of a
/// frame's painting; `window` names the window whose nodes are painting.
struct FrameView {
    views: Vec<PickerView>,
    window: Option<WinId>,
    hosts: HashMap<String, WinId>,
    previews: HashSet<String>,
}

thread_local! {
    static FRAME: RefCell<Option<FrameView>> = const { RefCell::new(None) };
}

/// Run `f` with `views` reachable by the picker render nodes, and return
/// what `f` returned plus what its nodes recorded: the window that painted
/// each picker's nodes, and the pickers whose preview node was painted.
pub(super) fn scope<R>(
    views: Vec<PickerView>,
    f: impl FnOnce() -> R,
) -> (R, HashMap<String, WinId>, HashSet<String>) {
    let previous = FRAME.with(|slot| slot.borrow_mut().take());
    FRAME.with(|slot| {
        slot.borrow_mut().replace(FrameView {
            views,
            window: None,
            hosts: HashMap::new(),
            previews: HashSet::new(),
        })
    });
    let out = f();
    let taken = FRAME.with(|slot| slot.borrow_mut().take());
    FRAME.with(|slot| *slot.borrow_mut() = previous);
    match taken {
        Some(frame) => (out, frame.hosts, frame.previews),
        None => (out, HashMap::new(), HashSet::new()),
    }
}

/// Paint `f`'s nodes as window `win`: a picker node it draws binds its
/// picker to that window, which is where the picker's keys then go.
pub(super) fn in_window<R>(win: WinId, f: impl FnOnce() -> R) -> R {
    let previous = FRAME.with(|slot| {
        slot.borrow_mut()
            .as_mut()
            .map(|frame| frame.window.replace(win))
    });
    let out = f();
    if let Some(previous) = previous {
        FRAME.with(|slot| {
            if let Some(frame) = slot.borrow_mut().as_mut() {
                frame.window = previous;
            }
        });
    }
    out
}

/// The picker `id`'s view, when one is open in nodes mode. Records the
/// window that asked, for key routing.
fn find(id: &str) -> Option<PickerView> {
    FRAME.with(|slot| {
        let mut slot = slot.borrow_mut();
        let frame = slot.as_mut()?;
        let view = frame.views.iter().find(|v| v.id == id)?.clone();
        if let Some(win) = frame.window {
            frame.hosts.insert(id.to_string(), win);
        }
        Some(view)
    })
}

/// The picker `id` showed a preview this frame: its preview cache stays
/// fresh from now on.
fn showed_preview(id: &str) {
    FRAME.with(|slot| {
        if let Some(frame) = slot.borrow_mut().as_mut() {
            frame.previews.insert(id.to_string());
        }
    });
}

// ---- the node painters -------------------------------------------------

/// The picker's query line: the prefix, the query with a block cursor at
/// its end (the query is edited at its end), and the match count at the
/// right edge, on the picker's query row style. A picker that is not open
/// paints nothing.
pub(super) fn paint_query(node: PickerNode, frame: &mut ratatui::Frame, area: Rect) {
    use ratatui::text::{Line, Span};
    use ratatui::widgets::Paragraph;
    use unicode_width::UnicodeWidthStr;

    let Some(view) = find(&node.picker) else {
        return;
    };
    if area.width < 4 || area.height < 1 {
        return;
    }
    let styles = &view.styles;
    let count = format!("{}/{}", view.shown.len(), view.items.len());
    let prefix = crate::text::ellipsize(
        view.query_prefix.as_deref().unwrap_or("\u{203a} "),
        (area.width as usize).saturating_sub(1),
    );
    let query_width = (area.width as usize).saturating_sub(count.width() + 2 + prefix.width());
    let query = crate::text::ellipsize_start(&view.query, query_width);
    let cursor = area.x + (prefix.width() + query.width()) as u16;
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(prefix, styles.prompt),
            Span::styled(pad_to(&query, query_width), styles.item),
            Span::styled(format!("  {count}"), styles.dim),
        ]))
        .style(styles.query),
        Rect { height: 1, ..area },
    );
    // The cursor is drawn in the buffer: the terminal's own cursor stays
    // with whatever field the focused window shows, and a picker in a
    // window is one view of it among others.
    let x = cursor.min(area.right().saturating_sub(1));
    if let Some(cell) = frame
        .buffer_mut()
        .cell_mut(ratatui::layout::Position::new(x, area.y))
    {
        cell.set_style(styles.prompt.add_modifier(Modifier::REVERSED));
    }
}

/// The picker's visible entries: the shared list body, sized to the node's
/// rect, with a scrollbar in the last column while the list overflows
/// (`rb.opt.ui.picker.scrollbar`). A picker that is not open paints
/// nothing.
pub(super) fn paint_list(
    node: PickerNode,
    frame: &mut ratatui::Frame,
    area: Rect,
    themes: &ThemeRegistry,
) {
    let Some(view) = find(&node.picker) else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    let rows = view.rows();
    let (total, start) = rows.window(&view.query, area.height as usize);
    let bar = view.scrollbar && total > area.height as usize && area.width > 1;
    let body = Rect {
        width: area.width - u16::from(bar),
        ..area
    };
    frame.render_widget(
        rows.body(
            &view.query,
            view.error.as_deref(),
            area.height as usize,
            body.width,
            &view.styles,
            themes,
        ),
        body,
    );
    if bar {
        super::overlay::paint_scrollbar(
            frame,
            area,
            false,
            super::overlay::ScrollSpan {
                origin: super::overlay::ScrollOrigin::Top,
                offset: start as u64,
                total: total as u64,
                viewport: area.height as u64,
            },
            &view.glyphs,
            view.styles.scrollbar,
            view.styles.scrollbar_thumb,
        );
    }
}

/// The preview of the picker's highlighted entry, from the cache the
/// runtime keeps for it. A picker that is not open, or one whose preview
/// has not been asked for yet, paints nothing.
pub(super) fn paint_preview(
    node: PickerNode,
    frame: &mut ratatui::Frame,
    area: Rect,
    themes: &ThemeRegistry,
    floats: &mut Vec<DeferredFloat>,
) {
    let Some(view) = find(&node.picker) else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    showed_preview(&node.picker);
    let preview = match &view.preview {
        Some(PreviewView::Node(node)) => (**node).clone(),
        Some(PreviewView::Error(e)) => crate::recovery::component_error_node("preview", e),
        None => return,
    };
    super::render::render_node_collecting(preview, frame, area, themes, floats);
}

// ---- heights -----------------------------------------------------------

/// The query line is one row, whatever the picker holds.
pub(super) fn query_height() -> u16 {
    1
}

/// The rows the list asks for when nothing constrains it: every row it
/// holds, headings included, up to the picker's row cap (`max_height`, or
/// the compact default), and at least one so an empty list still shows its
/// message.
pub(super) fn list_height(node: &PickerNode) -> u16 {
    find(&node.picker).map_or(1, |view| {
        view.rows()
            .slot_count(&view.query)
            .min(view.rows_cap)
            .max(1) as u16
    })
}

/// The rows the preview asks for: its node's own height, when the cache
/// holds one.
pub(super) fn preview_height(node: &PickerNode, width: u16) -> u16 {
    let Some(view) = find(&node.picker) else {
        return 1;
    };
    match &view.preview {
        Some(PreviewView::Node(n)) => super::render::preferred_height(n, width),
        _ => 1,
    }
}
