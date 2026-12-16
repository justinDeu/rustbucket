use super::*;

// RenderNode → ratatui buffer
// ---------------------------------------------------------------------------

/// A float node held back from normal stack flow during traversal, paired
/// with the rect it was collected in. `context` is what its anchor and
/// percentage dimensions resolve against.
pub struct DeferredFloat {
    pub node: crate::render_tree::FloatNode,
    pub context: Rect,
    /// The `src` of the tagged subtree the float was collected in, while
    /// `/inspect` records: the float paints after that subtree is left.
    pub src: Option<String>,
}

/// Blank every cell that holds a control character.
///
/// The backend writes cell contents to the terminal as they are, so a control
/// character in a cell is acted on instead of shown: a tab moves the cursor
/// to a tab stop and the rest of the row lands in the wrong cells, an ESC
/// starts an escape sequence. Text reaches cells from model output, tool
/// output, file names and user config, and ratatui's `Paragraph` drops only
/// newlines, so the finished frame is checked once, here.
pub(crate) fn scrub_control_cells(buffer: &mut ratatui::buffer::Buffer) {
    for cell in &mut buffer.content {
        let symbol = cell.symbol();
        // The one control sequence a frame may carry is a link's, which only
        // `hyperlink::mark` writes.
        if symbol.contains(char::is_control) && !crate::hyperlink::is_link_cell(symbol) {
            cell.set_symbol(" ");
        }
    }
}

/// Walk a RenderNode tree and emit content into a ratatui frame area.
pub fn render_node_into(node: RenderNode, frame: &mut ratatui::Frame, area: Rect) {
    let themes = ThemeRegistry::default();
    render_node_into_styled(node, frame, area, &themes);
}

/// Render a tree, then draw any floats it produced. Self-contained: floats
/// anchor and clamp against `area`. Callers that want floats from several
/// panels ordered by `z` across the whole frame should instead collect with
/// [`render_node_collecting`] and drain the shared list through
/// [`draw_floats`] once every panel has been walked.
pub fn render_node_into_styled(
    node: RenderNode,
    frame: &mut ratatui::Frame,
    area: Rect,
    themes: &ThemeRegistry,
) {
    let mut floats = Vec::new();
    render_node_collecting(node, frame, area, themes, &mut floats);
    draw_floats(frame, area, themes, &mut floats);
}

/// The recursive worker. Emits every node except `Float`, which it defers
/// into `floats` (paired with the current `area` as its positioning
/// context) so overlays can be drawn after normal flow.
pub fn render_node_collecting(
    node: RenderNode,
    frame: &mut ratatui::Frame,
    area: Rect,
    themes: &ThemeRegistry,
    floats: &mut Vec<DeferredFloat>,
) {
    use ratatui::text::{Line as RatatuiLine, Span, Text};
    use ratatui::widgets::{Gauge, List, ListItem, Paragraph, Wrap};

    if area.width == 0 || area.height == 0 {
        return;
    }

    if let Some(id) = node.id() {
        super::scroll::note_hit(id, area);
    }

    match node {
        RenderNode::Text(t) => {
            super::inspection::styled_with(
                t.style.as_deref(),
                t.fg.as_deref(),
                t.bg.as_deref(),
                area,
            );
            let style = with_colors(themes, style_for(themes, t.style.as_deref()), &t.fg, &t.bg);
            let text = pad_lines(t.text, t.min_width);
            let para = Paragraph::new(text).style(style).wrap(Wrap { trim: false });
            frame.render_widget(para, area);
        }

        RenderNode::Line(l) => {
            if l.spans.iter().any(|s| s.id.is_some()) {
                super::diagrams::mark(&l.spans, area);
            }
            super::inspection::styled(l.style.as_deref(), area);
            let base_style = style_for(themes, l.style.as_deref());
            if super::inspection::recording() {
                record_line_spans(&l.spans, l.align, area);
            }
            note_line_caret(&l.spans, l.align, area);
            let mut spans: Vec<Span> = l
                .spans
                .into_iter()
                .map(|s| {
                    let style =
                        with_colors(themes, style_for(themes, s.style.as_deref()), &s.fg, &s.bg);
                    Span::styled(pad_lines(s.text, s.min_width), style)
                })
                .collect();
            if let Some(fill) = l.fill.as_deref() {
                // The fill takes the cells the spans leave, on the side or
                // sides `align` leaves free, in the line's style.
                let used: usize = spans.iter().map(|s| crate::text::width(&s.content)).sum();
                let free = usize::from(area.width).saturating_sub(used);
                let (before, after) = match l.align {
                    crate::render_tree::LineAlign::Left => (0, free),
                    crate::render_tree::LineAlign::Center => (free / 2, free - free / 2),
                    crate::render_tree::LineAlign::Right => (free, 0),
                };
                if before > 0 {
                    spans.insert(0, Span::raw(fill.repeat(before)));
                }
                if after > 0 {
                    spans.push(Span::raw(fill.repeat(after)));
                }
            }
            let alignment = match l.align {
                crate::render_tree::LineAlign::Left => ratatui::layout::Alignment::Left,
                crate::render_tree::LineAlign::Center => ratatui::layout::Alignment::Center,
                crate::render_tree::LineAlign::Right => ratatui::layout::Alignment::Right,
            };
            let para = Paragraph::new(Text::from(RatatuiLine::from(spans)))
                .style(base_style)
                .alignment(alignment);
            frame.render_widget(para, area);
        }

        RenderNode::VStack(s) => {
            if s.children.is_empty() {
                return;
            }
            if !s.constraints.is_empty() {
                let solved = resolve_stack_constraints(&s.constraints, s.children.len());
                let areas = ratatui::layout::Layout::vertical(solved)
                    .spacing(s.gap)
                    .split(area);
                // Floats go to the frame's list, so their order by `z` holds
                // across the whole tree.
                for (child, rect) in s.children.into_iter().zip(areas.iter()) {
                    render_node_collecting(child, frame, *rect, themes, floats);
                }
                return;
            }
            let mut y = area.y;
            let bottom = area.bottom();
            let last_index = s.children.len().saturating_sub(1);
            for (i, child) in s.children.into_iter().enumerate() {
                if y >= bottom {
                    break;
                }
                let remaining = bottom - y;
                let desired = if i == last_index {
                    remaining
                } else {
                    preferred_height(&child, area.width).min(remaining).max(1)
                };
                let child_area = Rect {
                    x: area.x,
                    y,
                    width: area.width,
                    height: desired,
                };
                render_node_collecting(child, frame, child_area, themes, floats);
                y = y.saturating_add(desired).saturating_add(s.gap);
            }
        }

        RenderNode::HStack(s) => {
            let n = s.children.len();
            if n == 0 {
                return;
            }
            if !s.constraints.is_empty() {
                let solved = resolve_stack_constraints(&s.constraints, n);
                let areas = ratatui::layout::Layout::horizontal(solved)
                    .spacing(s.gap)
                    .split(area);
                // Floats go to the frame's list, so their order by `z` holds
                // across the whole tree.
                for (child, rect) in s.children.into_iter().zip(areas.iter()) {
                    render_node_collecting(child, frame, *rect, themes, floats);
                }
                return;
            }
            let widths = even_widths_with_minimums(&s.children, area.width);
            let mut x = area.x;
            for (child, width) in s.children.into_iter().zip(widths) {
                if x >= area.right() {
                    break;
                }
                let child_area = Rect {
                    x,
                    y: area.y,
                    width: width.min(area.right() - x),
                    height: area.height,
                };
                x = x.saturating_add(width);
                render_node_collecting(child, frame, child_area, themes, floats);
            }
        }

        RenderNode::Card(c) => {
            use crate::render_tree::CardBorder;
            let border = c.border.unwrap_or_default();
            let style = style_for(themes, c.style.as_deref());
            let title_style = c
                .title_style
                .as_deref()
                .map(|name| style_for(themes, Some(name)))
                .unwrap_or(style);
            let footer_style = style_for(themes, c.footer_style.as_deref().or(Some("body.dim")));
            let title = c.title.filter(|t| !t.is_empty());
            let rects = card_rects(
                area,
                &c.border,
                c.padding,
                title.is_some(),
                c.footer.is_some(),
            );
            // A borderless card takes no style of its own: its title and
            // children bring theirs.
            let fill = if border == CardBorder::None {
                ratatui::style::Style::default()
            } else {
                style
            };
            // The chrome paints the card's own style over the whole box and
            // its border, and the labels over their own runs.
            if border != CardBorder::None {
                super::inspection::styled(c.style.as_deref(), area);
            }
            if let Some(run) = rects.title
                && title.is_some()
            {
                super::inspection::styled_span(
                    c.title_style.as_deref().or(c.style.as_deref()),
                    run.y,
                    run.x,
                    run.width,
                );
            }
            if let Some(run) = rects.footer
                && c.footer.is_some()
            {
                super::inspection::styled_span(
                    c.footer_style.as_deref().or(Some("body.dim")),
                    run.y,
                    run.x,
                    run.width,
                );
            }
            let label = |text: String, style, pos| super::overlay::ChromeLabel {
                pos,
                ..super::overlay::plain_label(text, style)
            };
            let under = super::overlay::BorderUnder::of(frame.buffer_mut(), rects.outer);
            super::overlay::paint_chrome(
                frame.buffer_mut(),
                &rects,
                &win_border(border),
                fill,
                style,
                &under,
                title.map(|t| label(t, title_style, c.title_pos)),
                c.footer.map(|f| label(f, footer_style, c.footer_pos)),
                themes,
            );
            if c.children.is_empty() || rects.inner.is_empty() {
                return;
            }
            render_node_collecting(
                RenderNode::VStack(crate::render_tree::StackNode {
                    id: None,
                    children: c.children,
                    gap: 0,
                    constraints: Vec::new(),
                }),
                frame,
                rects.inner,
                themes,
                floats,
            );
        }

        RenderNode::Table(t) if !t.widths.is_empty() => {
            render_sized_table(t, frame, area, themes);
        }

        RenderNode::Table(t) => {
            super::inspection::styled(t.style.as_deref(), area);
            // The columns flow with ` | ` between them, one row each: record
            // every cell's style over the run it takes.
            if super::inspection::recording() {
                super::inspection::note_record_path();
                for (y, row) in std::iter::once(&t.headers)
                    .filter(|headers| !headers.is_empty())
                    .chain(t.rows.iter())
                    .enumerate()
                {
                    if area.y.saturating_add(y as u16) >= area.bottom() {
                        break;
                    }
                    let mut x = area.x;
                    for (idx, cell) in row.iter().enumerate() {
                        if idx > 0 {
                            x = x.saturating_add(3);
                        }
                        let width = crate::text::width(&clean(cell.text.clone())) as u16;
                        let takes = width.min(area.right().saturating_sub(x));
                        if takes > 0 {
                            super::inspection::styled_span(
                                cell.style.as_deref().or(t.style.as_deref()),
                                area.y.saturating_add(y as u16),
                                x,
                                takes,
                            );
                        }
                        x = x.saturating_add(width);
                    }
                }
            }
            let table_style = style_for(themes, t.style.as_deref());
            let mut lines: Vec<RatatuiLine> = Vec::new();
            if !t.headers.is_empty() {
                lines.push(RatatuiLine::from(
                    t.headers
                        .iter()
                        .enumerate()
                        .flat_map(|(idx, h)| {
                            let mut spans = Vec::new();
                            if idx > 0 {
                                spans.push(Span::styled(" | ", table_style));
                            }
                            spans.push(Span::styled(
                                clean(h.text.clone()),
                                style_for(themes, h.style.as_deref()),
                            ));
                            spans
                        })
                        .collect::<Vec<_>>(),
                ));
            }
            for row in t.rows {
                lines.push(RatatuiLine::from(
                    row.iter()
                        .enumerate()
                        .flat_map(|(idx, c)| {
                            let mut spans = Vec::new();
                            if idx > 0 {
                                spans.push(Span::styled(" | ", table_style));
                            }
                            spans.push(Span::styled(
                                clean(c.text.clone()),
                                style_for(themes, c.style.as_deref()),
                            ));
                            spans
                        })
                        .collect::<Vec<_>>(),
                ));
            }
            let para = Paragraph::new(Text::from(lines)).style(table_style);
            frame.render_widget(para, area);
        }

        RenderNode::List(l) => {
            super::inspection::styled(l.style.as_deref(), area);
            let style = style_for(themes, l.style.as_deref());
            let items: Vec<ListItem> = l
                .items
                .iter()
                .map(|item| ListItem::new(extract_text(item)).style(style))
                .collect();
            frame.render_widget(List::new(items).style(style), area);
        }

        RenderNode::Gauge(g) => {
            super::inspection::styled(g.style.as_deref(), area);
            let ratio = g.ratio.clamp(0.0, 1.0) as f64;
            let style = style_for(themes, g.style.as_deref());
            let gauge = Gauge::default()
                .label(clean(g.label))
                .ratio(ratio)
                .gauge_style(style);
            frame.render_widget(gauge, area);
        }

        RenderNode::Tree(t) => {
            let mut rows = Vec::new();
            flatten_tree(&t, 0, &mut rows);
            // A tree's rows each carry their own style name, one row each.
            let recording = super::inspection::recording();
            if recording {
                super::inspection::note_record_path();
            }
            for (at, (_, style)) in rows.iter().enumerate().filter(|_| recording) {
                if area.y + at as u16 >= area.bottom() {
                    break;
                }
                super::inspection::styled_span(
                    style.as_deref(),
                    area.y + at as u16,
                    area.x,
                    area.width,
                );
            }
            let lines: Vec<RatatuiLine> = rows
                .into_iter()
                .map(|(text, style)| {
                    RatatuiLine::from(Span::styled(text, style_for(themes, style.as_deref())))
                })
                .collect();
            frame.render_widget(Paragraph::new(Text::from(lines)), area);
        }

        RenderNode::Link(l) => {
            super::inspection::styled(Some(l.style.as_deref().unwrap_or("markdown.link")), area);
            let style = style_for(themes, Some(l.style.as_deref().unwrap_or("markdown.link")));
            // One row: a link is a name, and a name that wraps would leave
            // half of it outside the cells the sequence covers.
            let flat: String = clean(l.text)
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let shown = crate::text::ellipsize(&flat, area.width as usize);
            let row = Rect { height: 1, ..area };
            frame.render_widget(Paragraph::new(shown.clone()).style(style), row);
            if crate::hyperlink::supported() {
                let width = unicode_width::UnicodeWidthStr::width(shown.as_str());
                crate::hyperlink::mark(frame.buffer_mut(), row, width as u16, &l.url);
            }
        }

        RenderNode::Input(i) => super::win_input::paint(i, frame, area, themes),
        RenderNode::PickerQuery(q) => super::picker_nodes::paint_query(q, frame, area),
        RenderNode::PickerList(l) => super::picker_nodes::paint_list(l, frame, area, themes),
        RenderNode::PickerPreview(p) => {
            super::picker_nodes::paint_preview(p, frame, area, themes, floats)
        }

        RenderNode::Scroll(s) => super::scroll::paint(s, frame, area, themes),

        RenderNode::Json(j) => {
            super::inspection::styled(j.style.as_deref(), area);
            let text = serde_json::to_string_pretty(&j.value).unwrap_or_default();
            let para = Paragraph::new(text).style(style_for(themes, j.style.as_deref()));
            frame.render_widget(para, area);
        }

        RenderNode::Spacer(_) => {}

        RenderNode::Float(f) => {
            // Defer: floats do not participate in stack flow. Their anchor
            // and percentage sizes resolve against the rect they were
            // collected in (`area`).
            floats.push(DeferredFloat {
                node: f,
                context: area,
                src: super::inspection::current_src(),
            });
        }

        RenderNode::Tagged(t) => {
            // A tagged subtree paints as its hook's: while `/inspect`
            // records the frame, every paint below is attributed to `src`.
            super::inspection::push_src(&t.src);
            render_node_collecting(*t.child, frame, area, themes, floats);
            super::inspection::pop_src();
        }
    }
}

/// A card's border as the chrome painter draws it.
fn win_border(border: crate::render_tree::CardBorder) -> crate::win_geometry::WinBorder {
    use crate::render_tree::CardBorder;
    use crate::win_geometry::WinBorder;
    match border {
        CardBorder::Plain => WinBorder::Plain,
        CardBorder::Rounded => WinBorder::Rounded,
        CardBorder::Thick => WinBorder::Thick,
        CardBorder::Double => WinBorder::Double,
        CardBorder::Horizontal => WinBorder::Horizontal,
        CardBorder::None => WinBorder::None,
    }
}

/// The rects of a card in `area`, the same way a window's chrome is laid out.
fn card_rects(
    area: Rect,
    border: &Option<crate::render_tree::CardBorder>,
    padding: crate::render_tree::Padding,
    title: bool,
    footer: bool,
) -> crate::win_geometry::WinRects {
    crate::win_geometry::chrome_rects(
        area,
        &win_border(border.unwrap_or_default()),
        padding,
        title,
        footer,
    )
}

/// Expand per-child stack constraints to exactly `n` ratatui constraints.
/// Children beyond the supplied constraints default to `Grow(1)`; extra
/// constraints past the child count are dropped.
fn resolve_stack_constraints(
    constraints: &[crate::render_tree::StackConstraint],
    n: usize,
) -> Vec<ratatui::layout::Constraint> {
    (0..n)
        .map(|i| {
            constraints
                .get(i)
                .map(|c| c.to_ratatui())
                .unwrap_or(ratatui::layout::Constraint::Fill(1))
        })
        .collect()
}

/// Draw every deferred float, lowest `z` first so higher-`z` overlays land
/// on top. Each float's child is walked with its own collector, so a float
/// nested inside another float's child is drawn afterwards (above its
/// parent). `frame_area` bounds every float rect. Drains `floats`.
pub fn draw_floats(
    frame: &mut ratatui::Frame,
    frame_area: Rect,
    themes: &ThemeRegistry,
    floats: &mut Vec<DeferredFloat>,
) {
    if floats.is_empty() {
        return;
    }
    // Stable sort keeps collection order among equal-`z` floats.
    floats.sort_by_key(|f| f.node.z);
    for deferred in std::mem::take(floats) {
        let f = deferred.node;
        let rect = resolve_float_rect(&f, deferred.context, frame_area);
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        super::inspection::region("float", "", rect);
        if f.clear {
            frame.render_widget(ratatui::widgets::Clear, rect);
        }
        if let Some(style_name) = &f.style {
            let style = style_for(themes, Some(style_name));
            frame.render_widget(ratatui::widgets::Block::default().style(style), rect);
        }
        let mut nested = Vec::new();
        let tagged = deferred.src.is_some();
        if let Some(src) = &deferred.src {
            super::inspection::push_src(src);
        }
        render_node_collecting(*f.child, frame, rect, themes, &mut nested);
        draw_floats(frame, frame_area, themes, &mut nested);
        if tagged {
            super::inspection::pop_src();
        }
    }
}

/// Resolve a float's on-screen rect: size it from its dimensions against the
/// context, place it per its anchor, apply the `(x, y)` offset, then clamp
/// the whole rect inside `frame_area`.
pub fn resolve_float_rect(
    f: &crate::render_tree::FloatNode,
    context: Rect,
    frame_area: Rect,
) -> Rect {
    use crate::render_tree::FloatAnchor;

    let w = resolve_float_dim(f.width, context.width)
        .max(1)
        .min(frame_area.width.max(1));
    let h = resolve_float_dim(f.height, context.height)
        .max(1)
        .min(frame_area.height.max(1));

    let free_x = context.width.saturating_sub(w);
    let free_y = context.height.saturating_sub(h);
    let (base_x, base_y) = match f.anchor {
        FloatAnchor::Center => (context.x + free_x / 2, context.y + free_y / 2),
        FloatAnchor::Top => (context.x + free_x / 2, context.y),
        FloatAnchor::Bottom => (context.x + free_x / 2, context.y + free_y),
        FloatAnchor::TopLeft | FloatAnchor::Absolute => (context.x, context.y),
        FloatAnchor::TopRight => (context.x + free_x, context.y),
        FloatAnchor::BottomLeft => (context.x, context.y + free_y),
        FloatAnchor::BottomRight => (context.x + free_x, context.y + free_y),
    };

    let x = apply_offset(base_x, f.x);
    let y = apply_offset(base_y, f.y);

    // Clamp so the rect stays fully within the frame.
    let max_x = frame_area.right().saturating_sub(w);
    let max_y = frame_area.bottom().saturating_sub(h);
    let x = x.clamp(frame_area.x, max_x.max(frame_area.x));
    let y = y.clamp(frame_area.y, max_y.max(frame_area.y));

    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

fn resolve_float_dim(dim: crate::render_tree::FloatDim, basis: u16) -> u16 {
    use crate::render_tree::FloatDim;
    match dim {
        FloatDim::Cells(c) => c,
        FloatDim::Percent(p) => ((basis as u32 * p.min(100) as u32) / 100) as u16,
    }
}

fn apply_offset(base: u16, offset: i16) -> u16 {
    (base as i32 + offset as i32).max(0) as u16
}

fn style_for(themes: &ThemeRegistry, style: Option<&str>) -> ratatui::style::Style {
    style
        .map(|name| themes.to_ratatui_style(name))
        .unwrap_or_default()
}

/// A span's color words, painted over its named style. A word a node carries
/// (`fg`/`bg`) wins over whatever the style set: the statusline's powerline
/// separators take the colours of the segments they sit between.
fn with_colors(
    themes: &ThemeRegistry,
    style: ratatui::style::Style,
    fg: &Option<String>,
    bg: &Option<String>,
) -> ratatui::style::Style {
    let mut style = style;
    if let Some(word) = fg {
        style = style.fg(themes.word_color(word));
    }
    if let Some(word) = bg {
        style = style.bg(themes.word_color(word));
    }
    style
}

pub(crate) fn preferred_height(node: &RenderNode, width: u16) -> u16 {
    match node {
        RenderNode::Text(t) => wrapped_line_count(&t.text, width),
        // Lines paint without wrapping; reserving wrapped rows here creates
        // phantom space and clips later rows in a pre-laid-out transcript.
        RenderNode::Line(_) => 1,
        RenderNode::Gauge(_) => 1,
        RenderNode::Spacer(s) => s.height.max(1),
        RenderNode::Card(c) => {
            let title = c.title.as_deref().is_some_and(|t| !t.is_empty());
            let rects = card_rects(
                Rect::new(0, 0, width, u16::MAX),
                &c.border,
                c.padding,
                title,
                c.footer.is_some(),
            );
            let chrome = u16::MAX - rects.inner.height;
            let child_height: u16 = c
                .children
                .iter()
                .map(|child| preferred_height(child, rects.inner.width.max(1)))
                .fold(0u16, u16::saturating_add);
            // A bordered card shows a row inside its border even when empty.
            let least = if c.border == Some(crate::render_tree::CardBorder::None) {
                1
            } else {
                chrome + 1
            };
            child_height.saturating_add(chrome).max(least)
        }
        RenderNode::VStack(s) => s
            .children
            .iter()
            .map(|child| preferred_height(child, width))
            .fold(0u16, u16::saturating_add)
            .saturating_add(
                s.gap
                    .saturating_mul(s.children.len().saturating_sub(1) as u16),
            )
            .max(1),
        RenderNode::HStack(s) => {
            let child_width = (width / s.children.len().max(1) as u16).max(1);
            s.children
                .iter()
                .map(|child| preferred_height(child, child_width))
                .max()
                .unwrap_or(1)
        }
        RenderNode::Table(t) => (t.rows.len() + usize::from(!t.headers.is_empty())) as u16,
        RenderNode::List(l) => l.items.len().max(1) as u16,
        RenderNode::Tree(t) => visible_tree_rows(t),
        RenderNode::Link(_) => 1,
        RenderNode::Input(i) => super::win_input::preferred_height(i, width),
        RenderNode::PickerQuery(_) => super::picker_nodes::query_height(),
        RenderNode::PickerList(l) => super::picker_nodes::list_height(l),
        RenderNode::PickerPreview(p) => super::picker_nodes::preview_height(p, width),
        // A scroll region takes the height its layout gives it, so its
        // natural height is the content's.
        RenderNode::Scroll(s) => preferred_height(&s.child, width).max(1),
        RenderNode::Json(j) => wrapped_line_count(&j.value.to_string(), width).max(4),
        // Floats are lifted out of stack flow, so they claim no flow height.
        RenderNode::Float(_) => 0,
        // The tag is not a node: what it wraps is what measures.
        RenderNode::Tagged(t) => preferred_height(&t.child, width),
    }
}

fn wrapped_line_count(text: &str, width: u16) -> u16 {
    let width = width.max(1);
    let mut rows = 0usize;
    for line in text.split('\n') {
        let len = visual_width(line);
        rows += len.max(1).div_ceil(width as usize);
    }
    rows.max(1) as u16
}

fn extract_text(node: &RenderNode) -> String {
    match node {
        RenderNode::Text(t) => t.text.clone(),
        RenderNode::Line(l) => l
            .spans
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(""),
        RenderNode::Card(c) => c.title.clone().unwrap_or_default(),
        RenderNode::Link(l) => l.text.clone(),
        RenderNode::Tagged(t) => extract_text(&t.child),
        _ => String::new(),
    }
}

/// The rows a tree shows: each node's label behind its indent and a marker
/// for whether it is open, with the style of the label.
fn flatten_tree(
    node: &crate::render_tree::TreeNode,
    depth: usize,
    rows: &mut Vec<(String, Option<String>)>,
) {
    let indent = "  ".repeat(depth);
    let marker = match (node.children.is_empty(), node.expanded) {
        (true, _) => "  ",
        (false, true) => "\u{25be} ",
        (false, false) => "\u{25b8} ",
    };
    let label: String = clean(node.label.text.clone())
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    rows.push((format!("{indent}{marker}{label}"), node.label.style.clone()));
    if node.expanded {
        for child in &node.children {
            flatten_tree(child, depth + 1, rows);
        }
    }
}

fn visible_tree_rows(node: &crate::render_tree::TreeNode) -> u16 {
    fn count(node: &crate::render_tree::TreeNode) -> usize {
        1 + if node.expanded {
            node.children.iter().map(count).sum()
        } else {
            0
        }
    }
    count(node).min(u16::MAX as usize) as u16
}

/// `text` as it is painted: without escape sequences and control characters,
/// and with tabs spread over spaces. Text with none of them is returned as it
/// is, which is nearly all of it.
/// `text` as the painter shows it: escape sequences gone, tabs spaced, other
/// control characters dropped; line breaks kept, which a one-row paint drops.
pub(crate) fn clean_text(text: String) -> String {
    clean(text)
}

fn clean(text: String) -> String {
    let plain = |b: u8| (b >= 0x20 && b != 0x7f) || b == b'\n';
    if text.bytes().all(plain) {
        text
    } else {
        crate::render_tree::sanitize_text(&text)
    }
}

/// Attribute each span's own style over the run of cells it takes, not the
/// line's whole area, while `/inspect` records the frame. A no-op on an
/// ordinary frame. A span with a newline paints rows the paragraph breaks on
/// its own; the line's area-level paint already covers those.
fn record_line_spans(
    spans: &[crate::render_tree::TextNode],
    align: crate::render_tree::LineAlign,
    area: Rect,
) {
    super::inspection::note_record_path();
    let widths: Vec<usize> = spans
        .iter()
        .map(|s| padded_width(&s.text, s.min_width))
        .collect();
    let used: usize = widths.iter().sum();
    let free = usize::from(area.width).saturating_sub(used);
    let before = match align {
        crate::render_tree::LineAlign::Left => 0,
        crate::render_tree::LineAlign::Center => free / 2,
        crate::render_tree::LineAlign::Right => free,
    };
    let mut x = area.x.saturating_add(before as u16);
    for (span, width) in spans.iter().zip(widths) {
        let width = width as u16;
        let takes = width.min(area.right().saturating_sub(x));
        if takes > 0 && !span.text.contains('\n') {
            super::inspection::styled_span_with(
                span.style.as_deref(),
                span.fg.as_deref(),
                span.bg.as_deref(),
                area.y,
                x,
                takes,
            );
        }
        x = x.saturating_add(width);
    }
}

thread_local! {
    /// The caret cell of the paint in progress: `None` outside a
    /// [`caret_scope`], `Some(None)` inside one until a caret span paints.
    static CARET: std::cell::Cell<Option<Option<ratatui::layout::Position>>> =
        const { std::cell::Cell::new(None) };
}

/// Run a paint and answer where the first span marked `caret` landed, if
/// it landed on screen: the cell a card's text field puts the terminal
/// cursor on.
pub(crate) fn caret_scope<R>(paint: impl FnOnce() -> R) -> (R, Option<ratatui::layout::Position>) {
    let outer = CARET.replace(Some(None));
    let out = paint();
    let caret = CARET.replace(outer).flatten();
    (out, caret)
}

/// Note the cell of the line's caret span, the first in the scope winning.
/// A line is one row, so the span's cell is the widths before it, past
/// what the alignment leaves free.
fn note_line_caret(
    spans: &[crate::render_tree::TextNode],
    align: crate::render_tree::LineAlign,
    area: Rect,
) {
    if area.is_empty() || !matches!(CARET.get(), Some(None)) {
        return;
    }
    let Some(at) = spans.iter().position(|span| span.caret) else {
        return;
    };
    let width = |span: &crate::render_tree::TextNode| padded_width(&span.text, span.min_width);
    let used: usize = spans.iter().map(width).sum();
    let free = usize::from(area.width).saturating_sub(used);
    let before = match align {
        crate::render_tree::LineAlign::Left => 0,
        crate::render_tree::LineAlign::Center => free / 2,
        crate::render_tree::LineAlign::Right => free,
    } + spans[..at].iter().map(width).sum::<usize>();
    let Ok(before) = u16::try_from(before) else {
        return;
    };
    let x = area.x.saturating_add(before);
    if x >= area.right() {
        return;
    }
    // Inside a `scroll` node the line paints into the node's scratch
    // buffer: the caret is on screen only where the band copies it.
    if let Some(cell) = super::scroll::shifted_cell(x, area.y) {
        CARET.set(Some(Some(cell)));
    }
}

/// The width [`pad_lines`] gives `text`, without building it.
fn padded_width(text: &str, min: Option<u16>) -> usize {
    let text = &clean(text.to_string());
    let Some(min) = min.map(usize::from).filter(|m| *m > 0) else {
        return crate::text::width(text);
    };
    text.split('\n')
        .map(|line| crate::text::width(line).max(min))
        .max()
        .unwrap_or(0)
}

/// `text` as `clean` paints it, with every line padded with spaces to `min`
/// cells.
pub(super) fn pad_lines(text: String, min: Option<u16>) -> String {
    let text = clean(text);
    let Some(min) = min.map(usize::from).filter(|m| *m > 0) else {
        return text;
    };
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(line);
        out.extend(std::iter::repeat_n(
            ' ',
            min.saturating_sub(visual_width(line)),
        ));
    }
    out
}

/// The width a child asks for at least: a text's `min_width`, or the sum of a
/// line's spans'.
fn min_width_of(node: &RenderNode) -> u16 {
    match node {
        RenderNode::Text(t) => t.min_width.unwrap_or(0),
        RenderNode::Line(l) => l.spans.iter().fold(0u16, |sum, span| {
            sum.saturating_add(span.min_width.unwrap_or(0))
        }),
        RenderNode::Tagged(t) => min_width_of(&t.child),
        _ => 0,
    }
}

/// The widths of the children of a stack with no constraints: an even share
/// each, and no less than the child's own minimum. When that is more than
/// the stack has, the children above their minimum give back in proportion
/// to what they hold over it. A stack whose minimums alone do not fit gives
/// each child a share of the width by its minimum.
pub(super) fn even_widths_with_minimums(children: &[RenderNode], total: u16) -> Vec<u16> {
    let n = children.len().max(1);
    let even = (total as usize / n).max(1) as u16;
    let mins: Vec<u16> = children.iter().map(min_width_of).collect();
    if mins.iter().all(|min| *min <= even) {
        return vec![even; children.len()];
    }
    let mut widths: Vec<u32> = mins.iter().map(|min| (*min).max(even) as u32).collect();
    let sum: u32 = widths.iter().sum();
    let total = total as u32;
    if sum > total {
        let mut over = sum - total;
        let extras: Vec<u32> = widths
            .iter()
            .zip(&mins)
            .map(|(width, min)| width - *min as u32)
            .collect();
        let extra_sum: u32 = extras.iter().sum();
        if extra_sum >= over {
            let mut cuts: Vec<u32> = extras.iter().map(|e| over * e / extra_sum.max(1)).collect();
            over -= cuts.iter().sum::<u32>();
            for (cut, extra) in cuts.iter_mut().zip(&extras) {
                if over == 0 {
                    break;
                }
                if *cut < *extra {
                    *cut += 1;
                    over -= 1;
                }
            }
            for (width, cut) in widths.iter_mut().zip(cuts) {
                *width -= cut;
            }
        } else {
            let min_sum: u32 = mins.iter().map(|m| *m as u32).sum::<u32>().max(1);
            for (width, min) in widths.iter_mut().zip(&mins) {
                *width = (*min as u32 * total / min_sum).max(1);
            }
        }
    }
    widths
        .into_iter()
        .map(|w| w.min(u16::MAX as u32) as u16)
        .collect()
}

/// A table with `widths`: each column its own rect, a cell cut to its column
/// with a `\u{2026}` where text was left out, the header row first.
fn render_sized_table(
    t: crate::render_tree::TableNode,
    frame: &mut ratatui::Frame,
    area: Rect,
    themes: &ThemeRegistry,
) {
    use ratatui::text::{Line as RatatuiLine, Span};
    use ratatui::widgets::Paragraph;

    let columns = t
        .rows
        .iter()
        .map(Vec::len)
        .chain(std::iter::once(t.headers.len()))
        .max()
        .unwrap_or(0);
    if columns == 0 {
        return;
    }
    let solved = resolve_stack_constraints(&t.widths, columns);
    let rects = ratatui::layout::Layout::horizontal(solved)
        .spacing(1)
        .split(area);
    let table_style = style_for(themes, t.style.as_deref());
    // The table's own style covers the area once; each cell below paints
    // its column's run of its row.
    super::inspection::styled(t.style.as_deref(), area);
    let header = (!t.headers.is_empty()).then_some(&t.headers);
    for (y, row) in header.into_iter().chain(t.rows.iter()).enumerate() {
        let Some(y) = u16::try_from(y).ok().filter(|y| *y < area.height) else {
            break;
        };
        for (cell, rect) in row.iter().zip(rects.iter()) {
            let flat: String = clean(cell.text.clone())
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let shown = crate::text::ellipsize(&flat, rect.width as usize);
            let style = table_style.patch(style_for(themes, cell.style.as_deref()));
            super::inspection::styled_span(
                cell.style.as_deref().or(t.style.as_deref()),
                area.y + y,
                rect.x,
                rect.width,
            );
            frame.render_widget(
                Paragraph::new(RatatuiLine::from(Span::styled(shown, style))),
                Rect {
                    x: rect.x,
                    y: area.y + y,
                    width: rect.width,
                    height: 1,
                },
            );
        }
    }
}

#[cfg(test)]
mod tagged_tests {
    use super::*;
    use crate::render_tree::{LineNode, TaggedNode, TextNode};

    fn tagged(child: RenderNode) -> RenderNode {
        RenderNode::Tagged(TaggedNode {
            src: "demo.row (user)".into(),
            child: Box::new(child),
        })
    }

    #[test]
    fn a_tag_hides_neither_the_min_width_nor_the_text_of_its_child() {
        let span = TextNode {
            id: None,
            text: "hello".into(),
            style: None,
            fg: None,
            bg: None,
            min_width: Some(9),
            caret: false,
        };
        let line = RenderNode::Line(LineNode {
            id: None,
            spans: vec![span.clone()],
            style: None,
            align: Default::default(),
            fill: None,
        });
        assert_eq!(min_width_of(&tagged(line)), 9);
        assert_eq!(extract_text(&tagged(RenderNode::Text(span))), "hello");
    }
}
