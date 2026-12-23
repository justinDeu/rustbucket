use super::*;
use ratatui::layout::Position;
use std::collections::HashMap;

/// Frame-constant `ctx` fields shared by every panel in a single draw.
///
/// Built once per frame by `build_panel_frame_ctx` and handed to each
/// `draw_panel`, which folds it into the per-panel `ctx` JSON alongside the
/// panel-specific fields (id, area, scroll offset).
pub(super) struct PanelFrameCtx {
    waiting_ms: Option<u64>,
    nav_index: Option<usize>,
    nav_count: usize,
    /// `ctx.input`: the buffer the input panel shows, and its cursor.
    input: mlua::Value,
    search: serde_json::Value,
    cursor_on: bool,
    prepared: BTreeMap<String, mlua::Function>,
}

/// Blank columns between a command name and its description in the
/// completion popup.
const AC_COLUMN_GAP: usize = 2;

/// One column of an autocomplete row, as the surface drew it.
fn ac_column_spans<'r>(row: &'r AcRow, column: &str) -> Option<&'r Vec<crate::lua::AcSpan>> {
    match column {
        "icon" => row.icon.as_ref(),
        "name" => Some(&row.name),
        "hint" => row.hint.as_ref(),
        "description" => row.description.as_ref(),
        "kind" => row.kind.as_ref(),
        _ => None,
    }
}

/// The width of one column's runs, in cells.
fn ac_spans_width(spans: &[crate::lua::AcSpan]) -> usize {
    spans
        .iter()
        .map(|span| crate::text::width(&span.text))
        .sum()
}

/// One item as the autocomplete surface sees it, borrowed whole.
fn ac_item_view(i: &AcItem) -> AcItemData<'_> {
    AcItemData {
        value: &i.value,
        description: &i.description,
        hint: i.hint.as_deref(),
        kind: i.kind,
        source: &i.source,
    }
}

/// Cut styled spans at `width` cells: whole spans while they fit, then
/// characters, and an ellipsis in the last cell that does fit. A column
/// never paints past its share of the row, and a cut says it was cut.
fn ac_truncate_spans(spans: Vec<ratatui::text::Span>, width: usize) -> Vec<ratatui::text::Span> {
    let ellipsis = "\u{2026}";
    let ellipsis_width = crate::text::width(ellipsis);
    let whole = spans
        .iter()
        .map(|span| crate::text::width(span.content.as_ref()))
        .sum::<usize>();
    if whole <= width {
        return spans;
    }
    let mut out = Vec::new();
    // Leave the ellipsis a cell of its own.
    let mut left = width.saturating_sub(ellipsis_width);
    for span in spans {
        if left == 0 {
            break;
        }
        let text = span.content.to_string();
        if crate::text::width(&text) <= left {
            left -= crate::text::width(&text);
            out.push(span);
            continue;
        }
        let mut cut = String::new();
        // Measure a base character together with the zero-width marks that
        // follow it: an emoji with a selector is one cell cluster two wide,
        // not a character and a free rider.
        let chars: Vec<char> = text.chars().collect();
        let mut at = 0;
        while at < chars.len() {
            let mut cluster = String::new();
            cluster.push(chars[at]);
            at += 1;
            while at < chars.len() && crate::text::width(&chars[at].to_string()) == 0 {
                cluster.push(chars[at]);
                at += 1;
            }
            let w = crate::text::width(&cluster);
            if w > left {
                break;
            }
            cut.push_str(&cluster);
            left -= w;
        }
        if !cut.is_empty() {
            out.push(ratatui::text::Span::styled(cut, span.style));
        }
        break;
    }
    if width > 0 {
        out.push(ratatui::text::Span::styled(
            ellipsis.to_string(),
            out.last()
                .map_or(ratatui::style::Style::new(), |span| span.style),
        ));
    }
    out
}

/// Split the name column's spans on the query's matched characters, so the
/// match style lands on those characters wherever the row drew them. The
/// positions are char indices into the column's concatenated text.
fn ac_match_overlay(
    spans: &[ratatui::text::Span<'_>],
    matched: &[usize],
    hl: ratatui::style::Style,
) -> Vec<ratatui::text::Span<'static>> {
    let mut out = Vec::with_capacity(spans.len() + matched.len());
    let mut at = 0usize;
    for span in spans {
        let style = span.style;
        let mut run = String::new();
        let mut run_matched = None;
        for (ci, ch) in span.content.chars().enumerate() {
            let is_match = matched.contains(&(at + ci));
            if run_matched.is_none() {
                run_matched = Some(is_match);
            }
            if run_matched == Some(is_match) {
                run.push(ch);
                continue;
            }
            out.push(ratatui::text::Span::styled(
                std::mem::take(&mut run),
                if run_matched.unwrap_or(false) {
                    hl
                } else {
                    style
                },
            ));
            run.push(ch);
            run_matched = Some(is_match);
        }
        if !run.is_empty() {
            out.push(ratatui::text::Span::styled(
                run,
                if run_matched.unwrap_or(false) {
                    hl
                } else {
                    style
                },
            ));
        }
        at += span.content.chars().count();
    }
    out
}

/// The panels drawn this frame, by id: what `relative = { panel = id }`
/// places against and `rb.ui.panel.rect` reports. A panel with no cells is
/// left out, as one that was not drawn.
pub(super) fn drawn_panels(panel_ids: &[(String, Rect)]) -> HashMap<String, Rect> {
    panel_ids
        .iter()
        .filter(|(_, rect)| !rect.is_empty())
        .cloned()
        .collect()
}

/// The rect no `rb.ui.win` window may touch this frame: while an approval is
/// up, the approval card in the input panel and the transcript above it,
/// which shows the call under review (a file tool's diff). One rect that
/// covers both.
pub(super) fn window_avoid(panel_ids: &[(String, Rect)], approval_active: bool) -> Option<Rect> {
    if !approval_active {
        return None;
    }
    panel_ids
        .iter()
        .filter(|(id, rect)| (id == "input" || id == "transcript") && !rect.is_empty())
        .map(|(_, rect)| *rect)
        .reduce(|a, b| a.union(b))
}

/// Run `draw`, then put back every cell of `keep` as it was. The window layer
/// draws through this with the approval rect, so no window, float or
/// backdrop is left over the card whatever the geometry said.
pub(super) fn keeping_rect(
    frame: &mut ratatui::Frame,
    keep: Option<Rect>,
    draw: impl FnOnce(&mut ratatui::Frame),
) {
    let keep = keep.map(|rect| rect.intersection(frame.area()));
    let Some(keep) = keep.filter(|rect| !rect.is_empty()) else {
        draw(frame);
        return;
    };
    let saved: Vec<ratatui::buffer::Cell> = keep
        .positions()
        .map(|position| frame.buffer_mut()[position].clone())
        .collect();
    draw(frame);
    let buffer = frame.buffer_mut();
    for (position, cell) in keep.positions().zip(saved) {
        buffer[position] = cell;
    }
}

impl TuiRuntime {
    /// An approval or a question card holds the keys: typing goes to the
    /// card, and only a field on it may show the terminal cursor.
    pub(super) fn card_holds_keys(&self) -> bool {
        self.cursor_holder() != super::inspection::CursorOwner::Screen
    }

    /// Who holds the keys, so who owns the frame's cursor: a question takes
    /// them before an approval (`handle_key` asks it first), an approval
    /// before the screen.
    pub(super) fn cursor_holder(&self) -> super::inspection::CursorOwner {
        use super::inspection::CursorOwner;
        if self.question_open() {
            CursorOwner::Question
        } else if self.surface.mode == "approval" && !self.snapshot.approval.batch.is_empty() {
            CursorOwner::Approval
        } else {
            CursorOwner::Screen
        }
    }

    /// The screen cell of the input cursor this frame: where the input panel
    /// put it, when that is inside the input's rect. A hidden input panel
    /// keeps the cursor of an earlier frame, so the rect check matters.
    pub(super) fn input_cursor(&self, panel_ids: &[(String, Rect)]) -> Option<Position> {
        let input = panel_ids
            .iter()
            .find(|(id, rect)| id == "input" && !rect.is_empty())?
            .1;
        let state = self.lua.panel_state("input")?;
        let position = Position::new(
            u16::try_from(state.get("cursor_x")?.as_u64()?).ok()?,
            u16::try_from(state.get("cursor_y")?.as_u64()?).ok()?,
        );
        input.contains(position).then_some(position)
    }

    pub(crate) fn draw(&mut self, frame: &mut ratatui::Frame) -> Result<()> {
        self.draw_in_area(frame, frame.area())
    }

    pub(super) fn draw_in_area(&mut self, frame: &mut ratatui::Frame, area: Rect) -> Result<()> {
        // A new frame names no cursor style until a layer places one.
        self.diagram_begin(area.height);
        let smooth = self.timing().smooth_streaming;
        let now = self.ui_now();
        if let Some(playback) = &mut self.playback {
            if smooth {
                playback.advance(&self.snapshot, now);
            } else {
                *playback = Default::default();
            }
        }
        super::inspection::begin_frame();
        // The nodes-mode pickers' views, installed for the frame: their
        // render nodes read them wherever they land, and the frame records
        // which window hosted a picker and which previews were shown.
        self.refresh_node_previews();
        let views = super::picker_nodes::views(self);
        let (result, hosts, previews) =
            super::picker_nodes::scope(views, || self.draw_frame(frame, area));
        // One owner for the cursor, chosen once the frame is drawn.
        if !self.diagrams_open() || !self.snapshot.approval.batch.is_empty() || self.question_open()
        {
            super::inspection::settle_cursor(frame, self.cursor_holder());
        }
        self.lua.approval_end_frame();
        // A frame that failed part-way leaves its grid behind; take it so the
        // next frame starts clean whatever it drew.
        let _ = super::inspection::end_grid();
        self.lua_ui.picker_hosts = hosts;
        self.lua_ui.picker_previews = previews;
        // Also after a frame that failed part-way: what it did draw is still
        // written to the terminal.
        super::render::scrub_control_cells(frame.buffer_mut());
        let ground = self.lua.registries.themes.lock().unwrap().ground();
        super::ground::paint_ground(frame.buffer_mut(), area, ground);
        self.paint_transcript_selection(frame.buffer_mut());
        self.draw_diagrams(frame, area);
        result
    }

    fn draw_frame(&mut self, frame: &mut ratatui::Frame, screen: Rect) -> Result<()> {
        self.surface.transcript_mouse_area = None;
        self.surface.transcript_jump_hint = None;
        self.lua.approval_begin_frame();
        // `/inspect` records the frame's paints into a grid; every other
        // frame's paints fall straight through the recording's `None`.
        if self.surface.inspection.is_some() {
            super::inspection::begin_grid(screen.width, screen.height);
        }
        // Who owns the card this frame settles first: a replacement that is
        // in keeps the `approval` mode off, and one that left while a batch
        // waits enters it, so everything below measures against the truth.
        self.reconcile_approval_replacement();
        let approval_active =
            self.surface.mode == "approval" && !self.snapshot.approval.batch.is_empty();
        // `screen` is for the overlays and the window layer. The layout gets
        // `area`: what docked windows leave of the screen, and all of it
        // while an approval is up (`solve_window_docks`).
        let area = self.solve_window_docks(screen, approval_active);
        self.lua.set_layout_viewport(area.width, area.height);
        let layout_id = self
            .lua
            .registries
            .layouts
            .lock()
            .unwrap()
            .active()
            .to_string();

        // Refresh local snapshot fields before either measuring or rendering.
        // Assign only changes so idle frames keep the serialization cache.
        // What waits in the queue of the session on screen: a child's own in
        // its view.
        let shown_queue = match &self.snapshot.observation {
            Some(observation) => &observation.view.queue,
            None => &self.snapshot.queue,
        };
        let queued: Vec<crate::state::QueuedMessageView> = shown_queue
            .iter()
            .map(|item| (item.text.as_str(), Some(item)))
            .chain(
                self.surface
                    .deferred_commands
                    .iter()
                    .map(|text| (text.as_str(), None)),
            )
            .enumerate()
            .map(|(i, (text, item))| match item {
                Some(item) => crate::state::QueuedMessageView::of_message(item, i),
                None => crate::state::QueuedMessageView::preview(text, i),
            })
            .collect();
        if self.snapshot.queued_messages != queued {
            self.snapshot.queued_messages = queued;
        }
        if let Ok(reg) = self.lua.registries.dictation.lock() {
            let mut snap = reg.snapshot();
            if snap.active {
                snap.spinner = Some(self.dictation_spinner());
            }
            if self.snapshot.dictation != snap {
                self.snapshot.dictation = snap;
            }
        }

        let available = !self.is_agent_running()
            && self.snapshot.observation.is_none()
            && self.snapshot.queued_messages.is_empty()
            && self.snapshot.approval.batch.is_empty()
            && self.snapshot.questions.is_empty()
            && !self.snapshot.dictation.active
            && self.surface.input.text.is_empty()
            && self.surface.mode == "insert";
        let recap = self.surface.recap.display(Instant::now(), available);
        if self.snapshot.recap.as_deref() != recap {
            self.snapshot.recap = recap.map(str::to_owned);
        }

        // Keep search highlights current as the transcript grows.
        // Only re-walks messages while a query is active; an idle session pays
        // nothing. It runs after the snapshot fields above are refreshed: it
        // serializes the snapshot, and a serialization between two refreshes
        // would break the chain its cache extends from.
        let search_start = Instant::now();
        if self.surface.search_query.is_some() || !self.surface.search_input.is_empty() {
            self.recompute_search_matches();
        }
        let search_us = search_start.elapsed().as_micros() as u64;

        // Preparation and painting share the same snapshot and context.
        let serialize_start = Instant::now();
        let serialize_count_before = self.snapshot.serialize_count();
        self.snapshot.serialized();
        let state_lua = self
            .lua
            .snapshot_to_value(&self.snapshot, &self.spinner_frame())?;
        let diag_lua = self.lua.json_to_value(self.diagnostics.serialized())?;
        let snapshot_reserialized = self.snapshot.serialize_count() != serialize_count_before;
        self.last_frame_timing = FrameDrawTiming {
            search_us,
            state_build_us: serialize_start.elapsed().as_micros() as u64,
            ..Default::default()
        };
        let mut frame_ctx = self.build_panel_frame_ctx(self.cursor_on())?;

        // Base hidden set (user toggles) plus any panel whose `when` predicate
        // evaluated false this frame. Predicates run once per frame here, not
        // per panel lookup.
        let mut hidden = self.surface.hidden_panels.clone();
        let predicates_start = Instant::now();
        hidden.extend(self.when_hidden_panels(&layout_id));
        {
            let layouts = self.lua.registries.layouts.lock().unwrap();
            let panels = self.lua.registries.panels.lock().unwrap();
            hidden.extend(
                layouts
                    .optional_panels(&layout_id)
                    .into_iter()
                    .filter(|id| panels.get(id).is_none()),
            );
        }
        self.last_frame_timing.layout_predicates_us = predicates_start.elapsed().as_micros() as u64;
        let mut approval_fit_transcript = false;
        let measure_deadline = Instant::now() + Duration::from_millis(50);
        let panel_rects: BTreeMap<String, Rect> = {
            let layouts = self.lua.registries.layouts.lock().unwrap().clone();
            layouts
                .solve_measured_checked(&layout_id, area, &hidden, &mut |panel, width| {
                    if panel.fit_content {
                        // Reserve native approval geometry before preparing content.
                        // Only the transcript waits for it: other fitted leaves
                        // size themselves, and the enlarged input covers them.
                        if approval_active && panel.panel_id == "transcript" {
                            approval_fit_transcript = true;
                            return None;
                        }
                        let (prepare, renderer) = {
                            let panels = self.lua.registries.panels.lock().unwrap();
                            let spec = panels.get(&panel.panel_id)?;
                            (spec.prepare_id.clone()?, spec.renderer_id.clone()?)
                        };
                        if self
                            .lua
                            .registries
                            .renderers
                            .lock()
                            .unwrap()
                            .is_disabled(&renderer)
                        {
                            return None;
                        }
                        let mut ctx =
                            self.panel_ctx(&panel.panel_id, Rect::new(0, 0, width, 0), &frame_ctx);
                        ctx["max_height"] = serde_json::json!(area.height);
                        return match self.lua.prepare_panel(
                            &prepare,
                            ctx,
                            (&state_lua, &diag_lua, &frame_ctx.input),
                        ) {
                            Ok((rows, render)) => {
                                frame_ctx.prepared.insert(panel.panel_id.clone(), render);
                                Some(rows)
                            }
                            Err(error) => {
                                self.diagnostics.push(UiDiagnostic {
                                    kind: UiDiagnosticKind::RendererError,
                                    severity: UiDiagnosticSeverity::Warning,
                                    message: format!(
                                        "panel prepare '{}': {error}; using declared constraint",
                                        panel.panel_id
                                    ),
                                    source: Some(layout_id.clone()),
                                    registry_id: Some(panel.panel_id.clone()),
                                });
                                None
                            }
                        };
                    }
                    let source = panel.measure.as_deref()?;
                    // Share the renderer's native wrap cache; only a bounded
                    // count, never the draft, crosses into the sizing VM.
                    let text = if self.surface.mode == "search" {
                        self.surface.search_input.as_str()
                    } else {
                        self.surface.input.text.as_str()
                    };
                    let options = self.lua.registries.options.lock().unwrap();
                    let input_options = options.input.merged(self.input_state(), self.plan_mode());
                    let geometry = crate::input_layout::geometry(width, &input_options);
                    let content_width = geometry.content_width;
                    drop(options);
                    let wrap_started = Instant::now();
                    let input_rows = self
                        .lua
                        .registries
                        .input_wrap
                        .lock()
                        .unwrap()
                        .rows(text, content_width)
                        .len()
                        .min(u16::MAX as usize) as u16;
                    // The budget bounds the Lua measure hooks of the frame,
                    // not the native wrap: the wrap is bounded, cached Rust
                    // work the layout cannot skip, and on a loaded machine
                    // the wall time of a cold huge paste put the frame over
                    // the budget before any hook ran. What it spent is given
                    // back, so the budget still measures hook time.
                    let deadline = measure_deadline + wrap_started.elapsed();
                    let measured = if Instant::now() >= deadline {
                        Err(anyhow!("layout frame measurement budget exceeded"))
                    } else {
                        self.lua.call_layout_measure(
                            source,
                            &self.snapshot,
                            width,
                            input_rows,
                            geometry.top.saturating_add(geometry.bottom),
                            deadline,
                        )
                    };
                    match measured {
                        Ok(rows) => Some(rows),
                        Err(error) => {
                            self.diagnostics.push(UiDiagnostic {
                                kind: UiDiagnosticKind::RendererError,
                                severity: UiDiagnosticSeverity::Warning,
                                message: format!(
                                    "layout measure '{}': {error}; using declared constraint",
                                    panel.panel_id
                                ),
                                source: Some(layout_id.clone()),
                                registry_id: Some(panel.panel_id.clone()),
                            });
                            None
                        }
                    }
                })
                .unwrap_or_else(|error| {
                    self.diagnostics.push(UiDiagnostic {
                        kind: UiDiagnosticKind::RendererError,
                        severity: UiDiagnosticSeverity::Warning,
                        message: error.to_string(),
                        source: Some(layout_id.clone()),
                        registry_id: Some(layout_id.clone()),
                    });
                    None
                })
                .unwrap_or_else(|| {
                    // Fallback: put everything in one rect.
                    let mut m = BTreeMap::new();
                    m.insert("transcript".to_string(), area);
                    m
                })
        };

        // A panel that captures keys and is not on screen this frame (a `when`
        // that turned false, a toggle, a layout without it) cannot hold the
        // keyboard: it would swallow keys with nothing to show for them.
        if self.focus_captures_keys()
            && let Some(focus) = self.surface.focus.as_deref()
            && !panel_rects
                .get(focus)
                .is_some_and(|rect| rect.width > 0 && rect.height > 0)
        {
            self.surface.focus = None;
        }

        // Render transcript before statusline so scroll metadata is current
        // when the statusline reads it in the same frame.
        let mut panel_ids: Vec<(String, Rect)> = panel_rects.into_iter().collect();
        panel_ids.sort_by_key(|(panel_id, _)| match panel_id.as_str() {
            "transcript" => 0,
            "statusline" => 2,
            _ => 1,
        });

        // Pending approval: give the input more rows from the transcript,
        // and drop the statusline. The transcript must lay out against its
        // remaining visible area, not render a full viewport under the card.
        // Only an explicitly fitted, full-width adjacent pair may move. Check
        // the declared geometry before native recovery can synthesize input.
        approval_fit_transcript &= !self.surface.approval_expanded
            && panel_ids
                .iter()
                .find(|(id, _)| id == "transcript")
                .is_some_and(|(_, transcript)| {
                    panel_ids.iter().any(|(id, input)| {
                        id == "input"
                            && !input.is_empty()
                            && transcript.x == area.x
                            && transcript.width == area.width
                            && input.x == area.x
                            && input.width == area.width
                            && transcript.bottom() == input.y
                    })
                });
        if approval_active {
            // Approval review is native safety UI, not an optional layout leaf.
            // Recover it even when `when`, measure=0, or the layout removed input.
            if !panel_ids
                .iter()
                .any(|(id, rect)| id == "input" && !rect.is_empty())
            {
                panel_ids.retain(|(id, _)| id != "input");
                panel_ids.push((
                    "input".into(),
                    Rect::new(area.x, area.bottom(), area.width, 0),
                ));
            }
            let input_width = panel_ids
                .iter()
                .find(|(id, _)| id == "input")
                .map(|(_, r)| r.width)
                .unwrap_or(area.width);
            // `d` toggles the full-height card for long bodies the folded
            // estimate would truncate.
            let wanted = if self.surface.approval_expanded {
                area.height.saturating_sub(1)
            } else {
                self.approval_card_height(area, input_width)
            };
            // A status line directly under the input leaves with the layout's
            // other panels: the review takes its row.
            let under_input = panel_ids
                .iter()
                .find(|(id, _)| id == "input")
                .map(|(_, r)| *r)
                .and_then(|input| {
                    panel_ids.iter().find_map(|(id, rect)| {
                        (id == "statusline"
                            && rect.y == input.bottom()
                            && rect.x == input.x
                            && rect.width == input.width)
                            .then_some(rect.bottom())
                    })
                });
            if let Some((_, input_rect)) = panel_ids.iter_mut().find(|(id, _)| id == "input") {
                let bottom = under_input.unwrap_or(input_rect.bottom());
                // The review sizes itself: the draft in the box, and the rows
                // a layout measured for it, do not change the card.
                let height = wanted
                    .min(bottom.saturating_sub(area.y))
                    .max(u16::from(area.height > 0));
                input_rect.y = bottom.saturating_sub(height);
                input_rect.height = height;
            }
            panel_ids.retain(|(id, _)| id != "statusline");
            if let Some(input) = panel_ids
                .iter()
                .find(|(id, _)| id == "input")
                .map(|(_, r)| *r)
            {
                for (id, rect) in &mut panel_ids {
                    // A side-by-side input does not occlude the transcript's
                    // full width. Keep its viewport intact in that case;
                    // Clear below covers only the actual input rectangle.
                    if id == "transcript"
                        && input.x <= rect.x
                        && input.right() >= rect.right()
                        && input.y < rect.bottom()
                        && input.bottom() > rect.y
                    {
                        rect.height = input.y.saturating_sub(rect.y);
                    }
                }
                // Custom panels must not paint on top of the enlarged input,
                // regardless of their lexical render order.
                panel_ids.retain(|(id, rect)| id == "input" || rect.intersection(input).is_empty());
            }
        }
        if approval_active && approval_fit_transcript {
            let transcript = panel_ids
                .iter()
                .find(|(id, _)| id == "transcript")
                .map(|(_, r)| *r);
            let preparation = {
                let panels = self.lua.registries.panels.lock().unwrap();
                panels
                    .get("transcript")
                    .and_then(|spec| Some((spec.prepare_id.clone()?, spec.renderer_id.clone()?)))
            };
            if let (Some(rect), Some((prepare, renderer))) = (transcript, preparation)
                && !self
                    .lua
                    .registries
                    .renderers
                    .lock()
                    .unwrap()
                    .is_disabled(&renderer)
            {
                let mut ctx =
                    self.panel_ctx("transcript", Rect::new(0, 0, rect.width, 0), &frame_ctx);
                ctx["max_height"] = serde_json::json!(rect.height);
                match self.lua.prepare_panel(
                    &prepare,
                    ctx,
                    (&state_lua, &diag_lua, &frame_ctx.input),
                ) {
                    Ok((rows, render)) => {
                        // The reservation is a hard ceiling: fitting can only
                        // release rows, never steal space from approval review.
                        let height = rows.min(rect.height);
                        for (id, panel) in &mut panel_ids {
                            if id == "transcript" {
                                panel.height = height;
                            } else if id == "input" {
                                panel.y = rect.y.saturating_add(height);
                            }
                        }
                        frame_ctx.prepared.insert("transcript".into(), render);
                    }
                    Err(error) => self.diagnostics.push(UiDiagnostic {
                        kind: UiDiagnosticKind::RendererError,
                        severity: UiDiagnosticSeverity::Warning,
                        message: format!(
                            "panel prepare 'transcript': {error}; using reserved geometry"
                        ),
                        source: Some(layout_id.clone()),
                        registry_id: Some("transcript".into()),
                    }),
                }
            }
        }
        panel_ids.retain(|(id, rect)| id == "transcript" || !rect.is_empty());
        let geometry: BTreeMap<_, _> = panel_ids.iter().cloned().collect();
        self.render_cache.nodes.retain(|id, _| {
            geometry
                .get(id)
                .is_some_and(|rect| self.render_cache.areas.get(id) == Some(rect))
        });
        self.surface
            .panel_state
            .retain(|id, _| geometry.contains_key(id));
        // Invalidate metadata only for panels that left the rendered geometry.
        // The registry also holds persistent state written by event and request
        // callbacks, including names that are not rendered panels.
        {
            let mut state = self.lua.registries.panel_state.lock().unwrap();
            let mut slots = self.lua.registries.item_maps.lock().unwrap();
            for id in self.render_cache.areas.keys() {
                if !geometry.contains_key(id) {
                    state.remove(id);
                    slots.remove(id);
                }
            }
        }
        self.render_cache.areas = geometry;

        let panels_start = Instant::now();
        // Floats returned by panels are held back from each panel's flow and
        // drawn together after every panel, sorted by z, so a higher-z float
        // from one panel can sit above another panel's content.
        let mut floats: Vec<super::DeferredFloat> = Vec::new();
        // Frame-constant ctx fields (nav position, waiting spinner, input, search
        // match) are the same for every panel, so build them once here instead
        // of rebuilding per panel. Counted toward the `ctx_us` split.
        self.last_frame_timing.ctx_us += panels_start.elapsed().as_micros() as u64;
        for (panel_id, rect) in &panel_ids {
            super::inspection::region("panel", panel_id, *rect);
            if approval_active && panel_id == "input" {
                // The card is safety UI: the transcript rows it covers are
                // wiped, and the runtime paints it — the rows the Lua card
                // answered, or the fallback card's when it answered none.
                // No Lua renderer, panel state or float of the input panel
                // runs while it holds the keys.
                frame.render_widget(ratatui::widgets::Clear, *rect);
                self.draw_approval_card(frame, *rect);
                continue;
            }
            let float_start = floats.len();
            self.draw_panel(
                frame,
                panel_id,
                *rect,
                &state_lua,
                &diag_lua,
                &frame_ctx,
                &mut floats,
            );
            if approval_active && panel_id != "input" {
                floats.truncate(float_start);
            }
        }
        // A replaced approval card drew none of this frame's panels: its
        // `show`/`update` run here with the input panel's rect as the
        // card's anchor (the panel does not grow under a replacement).
        let input_rect = panel_ids
            .iter()
            .find(|(id, _)| id == "input")
            .map(|(_, rect)| *rect)
            .unwrap_or_default();
        // Paint this after both panels so the shortcut can use an empty
        // stretch of the input border without taking a row from history.
        if !approval_active
            && !self.question_open()
            && self.surface.mode != "search"
            && let Some(rect) = self.render_cache.areas.get("transcript").copied()
        {
            self.paint_transcript_jump_hint(frame, rect, input_rect);
        }
        self.drive_approval_replacement(input_rect);
        let transcript_unobscured = floats.is_empty();
        if !floats.is_empty() {
            let themes = self.lua.registries.themes.lock().unwrap();
            super::draw_floats(frame, area, &themes, &mut floats);
        }

        self.last_frame_timing.panels_render_us = panels_start.elapsed().as_micros() as u64;
        let FrameDrawTiming {
            search_us,
            layout_predicates_us,
            state_build_us,
            ctx_us,
            lua_us,
            node_us,
            widget_us,
            state_us,
            lookup_us,
            store_us,
            panels_render_us,
        } = self.last_frame_timing;

        tracing::trace!(
            target: "rustbucket::tui::draw",
            panels = panel_ids.len(),
            snapshot_reserialized,
            search_us,
            layout_predicates_us,
            state_build_us,
            panels_render_us,
            ctx_us,
            lua_us,
            node_us,
            widget_us,
            state_us,
            lookup_us,
            store_us,
            "tui frame drawn"
        );

        // The screen's cursor: the input's, or a focused panel's field in
        // its place, which keeps the terminal's own shape as a window field
        // does. The frame's end hands it out only when no card holds the
        // keys.
        let cursor = self.input_cursor(&panel_ids);
        if let Some(position) = cursor {
            super::inspection::cursor(
                super::inspection::CursorOwner::Screen,
                position,
                self.input_cursor_style(),
            );
        }
        if let Some(cell) = self.lua_ui.panel_field_cursor.take() {
            super::inspection::cursor(super::inspection::CursorOwner::Screen, cell, None);
        }
        // What the windows hear of the input's cursor (`rb.ui.cursor_pos`, a
        // window `relative = "cursor"`): nothing while a card holds the keys,
        // since the frame's end hides it then.
        let cursor = cursor.filter(|_| !self.card_holds_keys());

        // Draw the inline autocomplete popup for a slash command or a
        // mention. A window that has the keys has them instead of the input,
        // and a popup not drawn is closed: the surface contract's open
        // revision follows what the user sees.
        let ac_items = if !self.lua_overlay_open() && !approval_active && !self.window_has_keys() {
            // The scripts' mention sources read what Lua sees of the session
            // (the roster of children, the input), so it is brought up to date
            // before they are asked.
            if self.lua.has_mention_sources()
                && matches!(self.autocomplete_context(), Some(AcContext::Mention { .. }))
            {
                self.publish_input();
            }
            self.compute_autocomplete_items()
        } else {
            Vec::new()
        };
        let opened = self.ac_surface_transition(!ac_items.is_empty());
        if !ac_items.is_empty()
            && let Some(input_rect) = panel_ids.iter().find(|(id, _)| id == "input")
        {
            // The popup rises from the input box and stops above the
            // status line, which it would otherwise cut in two.
            let mut anchor = input_rect.1;
            if let Some((_, status)) = panel_ids.iter().find(|(id, _)| id == "statusline")
                && status.bottom() == anchor.y
            {
                anchor.height += anchor.y - status.y;
                anchor.y = status.y;
            }
            self.draw_autocomplete_popup(frame, anchor, &ac_items, opened);
        }

        // `rb.ui.win` windows: above the panels, their floats and the input's
        // popup, below the legacy overlays and the toasts. Nothing covers the
        // approval card: the solver keeps out of it and `keeping_rect` puts
        // its cells back whatever was drawn. A frame no window draws on only
        // publishes the geometry mirrors.
        let parked = approval_active || self.question_open();
        if self.windows_will_draw(parked) {
            let geo = super::windows::FrameGeometry {
                screen,
                cursor,
                panels: drawn_panels(&panel_ids),
                avoid: window_avoid(&panel_ids, approval_active),
                approval_active,
            };
            let avoid = geo.avoid;
            keeping_rect(frame, avoid, |frame| {
                self.draw_windows(frame, &geo, &state_lua)
            });
        } else {
            self.windows_idle(screen, cursor, &panel_ids);
        }
        let transcript_unobscured = transcript_unobscured
            && !self
                .render_cache
                .areas
                .get("transcript")
                .is_some_and(|rect| self.windows_cover(*rect));

        // Native review must not be obscured by a parked picker. Input
        // routing uses the same priority and resumes those overlays later.
        if !approval_active {
            if !self.surface.modal_stack.is_empty() {
                self.draw_modal_overlay(frame, screen);
            }
            self.draw_lua_ui(frame, screen);
        }

        // A question the daemon waits on is drawn over everything.
        if self.question_open() {
            self.draw_question_card(frame, screen);
        }

        // The inspection overlay draws over the finished frame: the grid's
        // recording ends here, so the crosshair and the float it opens are
        // never part of the grid they show.
        if self.surface.inspection.is_some() {
            let grid = super::inspection::end_grid();
            // A card that owns the keys stays visible: the inspection
            // waits under it.
            if !approval_active && !self.question_open() {
                self.paint_inspection(frame, screen, grid);
            }
        }

        if transcript_unobscured && !self.transcript_mouse_blocked() {
            self.surface.transcript_mouse_area = self
                .render_cache
                .areas
                .get("transcript")
                .copied()
                .filter(|area| !area.is_empty());
        }
        Ok(())
    }

    /// Assemble the frame-constant `ctx` fields shared by every panel.
    ///
    /// These depend only on the frame's snapshot/surface state, not on the
    /// panel, so `draw` builds this once and hands a reference to each
    /// `draw_panel`. Previously each panel recomputed them — most cheaply, but
    /// `transcript_nav_position` walks the transcript item map, so paying it
    /// once per panel was the bulk of the per-frame ctx-assembly cost (#71).
    pub(super) fn build_panel_frame_ctx(&self, cursor_on: bool) -> Result<PanelFrameCtx> {
        let waiting_ms = self
            .surface
            .waiting_since
            .map(|since| since.elapsed().as_millis() as u64);
        let (nav_index, nav_count) = self.transcript_nav_position();
        // In search mode the input panel renders the in-progress query instead
        // of the saved draft, so typing reads as search input.
        // The cursor is a byte offset, like the input buffer's.
        let (input_text, input_cursor, input_selection) = if self.surface.mode == "search" {
            (
                self.surface.search_input.as_str(),
                self.surface.search_input.len(),
                None,
            )
        } else {
            (
                self.surface.input.text.as_str(),
                self.surface.input.cursor,
                self.surface.input.selection,
            )
        };
        let input = self.lua.input_value(
            input_text,
            input_cursor,
            input_selection,
            self.input_images(),
        )?;
        Ok(PanelFrameCtx {
            waiting_ms,
            nav_index,
            nav_count,
            input,
            search: self.search_panel_ctx(),
            cursor_on,
            prepared: BTreeMap::new(),
        })
    }

    pub(super) fn panel_ctx(
        &self,
        panel_id: &str,
        rect: Rect,
        frame_ctx: &PanelFrameCtx,
    ) -> serde_json::Value {
        serde_json::json!({
            "panel_id": panel_id,
            "area": { "x": rect.x, "y": rect.y, "width": rect.width, "height": rect.height },
            "scroll_offset": self.surface.scroll_offsets.get(panel_id).copied().unwrap_or(0),
            "mode": self.reported_mode(),
            "focus": self.surface.focus,
            "folds": self.surface.folds,
            "thinking_flipped": self.surface.thinking_flipped,
            "transcript_cursor": self.surface.transcript_cursor,
            "transcript_nav": {
                "active": self.surface.mode == "normal",
                "index": frame_ctx.nav_index,
                "count": frame_ctx.nav_count,
            },
            "waiting_ms": frame_ctx.waiting_ms,
            "cursor_on": frame_ctx.cursor_on,
            "stream_finished_id": self.playback.as_ref().and_then(playback::Playback::finished_id),
            "stream_visible_bytes": self.playback.as_ref().and_then(playback::Playback::visible_bytes),
            // An approval or a question holds the keys: the input draws
            // no cursor of its own.
            "card_has_keys": self.card_holds_keys(),
            "search": frame_ctx.search,
        })
    }

    /// Place the jump control at the foot of the transcript. Its painted
    /// cells are also its click target, including when it sits on the border.
    fn paint_transcript_jump_hint(&mut self, frame: &mut ratatui::Frame, rect: Rect, input: Rect) {
        use ratatui::text::{Line, Span};

        let Some((offset, _, _)) = self.surface.transcript_scroll else {
            return;
        };
        if offset == 0 || rect.height < 2 {
            return;
        }
        let hint = match self.lua.registries.options.lock() {
            Ok(options) => options.transcript.jump_hint.clone(),
            Err(_) => return,
        };
        if !hint.enabled {
            return;
        }
        // Leave the scrollbar its column. The default label can shed the
        // count and then the shortcut, but never show half a key.
        let room = usize::from(rect.width).saturating_sub(1);
        let key = self.transcript_bottom_key();
        let themes = self.lua.registries.themes.lock().unwrap();
        let action = themes.to_ratatui_style("ui.transcript.jump_hint");
        let line = if hint.uses_default_text() {
            let count = themes.to_ratatui_style("ui.transcript.jump_hint.count");
            let shortcut = themes.to_ratatui_style("ui.transcript.jump_hint.key");
            let mut line = Line::from(Span::styled(" ↓ Jump to bottom ", action));
            let rows = if offset == 1 {
                " 1 more row ".to_string()
            } else {
                format!(" {offset} more rows ")
            };
            let rows = Span::styled(rows, count);
            let key = key.map(|key| Span::styled(format!(" {key} "), shortcut));
            let key_width = key.as_ref().map_or(0, Span::width);
            if line.width() + rows.width() + key_width <= room {
                line.push_span(rows);
            }
            if line.width() + key_width > room {
                line = Line::from(Span::styled(" ↓ Bottom ", action));
            }
            if let Some(key) = key
                && line.width() + key_width <= room
            {
                line.push_span(key);
            }
            line
        } else {
            let text = hint.text.replace("{rows}", &offset.to_string());
            let text = match key {
                Some(key) => text.replace("{key}", &key),
                None => text.replace(" \u{b7} {key}", "").replace("{key}", ""),
            };
            Line::styled(format!(" {} ", text.trim()), action)
        };
        if line.width() > room {
            return;
        }
        let width = line.width() as u16;
        let x = rect.right() - 1 - width;
        let buffer = frame.buffer_mut();
        // Leave titles, warnings and custom panels alone. A layout with
        // no border keeps the original position inside the transcript.
        let on_border = !input.is_empty()
            && input.y == rect.bottom()
            && input.left() <= x
            && input.right() >= x + width
            && (x..x + width).all(|col| matches!(buffer[(col, input.y)].symbol(), "─" | "━" | "═"));
        let y = if on_border {
            input.y
        } else {
            rect.bottom() - 1
        };
        let pill = Rect::new(x, y, width, 1);
        buffer.set_line(x, y, &line, width);
        self.surface.transcript_jump_hint = Some(pill);
    }

    /// Paint the transcript's scrollbar: one column over the panel's rows,
    /// drawn here and not in Lua, so a scroll step costs no round trip. The
    /// panel's `scroll` report says where the viewport stands; the glyphs come
    /// from `rb.opt.ui.scrollbar`, the behavior from
    /// `rb.opt.ui.transcript.scrollbar`, the styles from the
    /// `ui.transcript.scrollbar(.thumb)` groups.
    fn paint_transcript_scrollbar(&self, frame: &mut ratatui::Frame, rect: Rect) {
        let Some((offset, total, viewport)) = self.surface.transcript_scroll else {
            return;
        };
        let (scrollbar, glyphs) = match self.lua.registries.options.lock() {
            Ok(options) => (
                options.transcript.scrollbar.clone(),
                options.scrollbar.clone(),
            ),
            Err(_) => return,
        };
        if !scrollbar.enabled || rect.height == 0 || rect.width == 0 {
            return;
        }
        // Auto-hide: the bar leaves this long after the report last changed.
        // 0 keeps it up while the transcript overflows.
        if scrollbar.auto_hide_ms > 0
            && self
                .surface
                .transcript_scroll_at
                .is_some_and(|at| at.elapsed() > Duration::from_millis(scrollbar.auto_hide_ms))
        {
            return;
        }
        // Offset 0 is the live bottom, so the thumb sits at the bottom there.
        let themes = self.lua.registries.themes.lock().unwrap();
        super::overlay::paint_scrollbar(
            frame,
            rect,
            scrollbar.side == "left",
            super::overlay::ScrollSpan {
                origin: super::overlay::ScrollOrigin::Bottom,
                offset,
                total,
                viewport,
            },
            &glyphs,
            themes.to_ratatui_style("ui.transcript.scrollbar"),
            themes.to_ratatui_style("ui.transcript.scrollbar.thumb"),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_panel(
        &mut self,
        frame: &mut ratatui::Frame,
        panel_id: &str,
        rect: Rect,
        state_lua: &mlua::Value,
        diagnostics_lua: &mlua::Value,
        frame_ctx: &PanelFrameCtx,
        floats: &mut Vec<super::DeferredFloat>,
    ) {
        let lookup_start = Instant::now();
        // Look up the panel's renderer callback.
        let renderer_id_opt: Option<String> = {
            let panels = self.lua.registries.panels.lock().unwrap();
            panels.get(panel_id).and_then(|p| p.renderer_id.clone())
        };

        let Some(renderer_id) = renderer_id_opt else {
            // Panel has no renderer: render nothing.
            return;
        };

        // Check if renderer is disabled.
        let is_disabled = {
            let renderers = self.lua.registries.renderers.lock().unwrap();
            renderers.is_disabled(&renderer_id)
        };
        self.last_frame_timing.lookup_us += lookup_start.elapsed().as_micros() as u64;

        if is_disabled {
            // Render a small error node from the last known error.
            let last_error = {
                let renderers = self.lua.registries.renderers.lock().unwrap();
                renderers
                    .failure_state(&renderer_id)
                    .map(|s| s.last_error.clone())
                    .unwrap_or_else(|| "renderer disabled".to_string())
            };
            let node = component_error_node(&renderer_id, &last_error);
            self.render_node_into_floats(frame, rect, node, floats);
            return;
        }

        // Build ctx JSON for the panel render call. This carries only the
        // small, per-panel fields; the large panel-invariant `state`,
        // `diagnostics` and `input` tables were converted to Lua once in
        // `draw()` and are set on the ctx inside `call_panel_render_shared`,
        // shared by reference across every panel. The frame-constant scalars
        // (`waiting_ms`, nav position, current search match) come pre-computed
        // in `frame_ctx`, also once per frame.
        let ctx_start = Instant::now();
        let ctx = self.panel_ctx(panel_id, rect, frame_ctx);

        // Time the `ctx` JSON assembly above; the conversion-to-Lua half of the
        // `ctx_us` split is measured inside `call_panel_render_shared` and folded
        // in via the returned splits.
        let ctx_assembly_us = ctx_start.elapsed().as_micros() as u64;
        let render_start = Instant::now();
        let render_result = self.lua.call_panel_render_shared(
            &renderer_id,
            panel_id,
            ctx,
            state_lua,
            diagnostics_lua,
            &frame_ctx.input,
            frame_ctx.prepared.get(panel_id),
        );
        let render_us = render_start.elapsed().as_micros() as u64;
        match render_result {
            Ok((node, splits)) => {
                let ctx_us = ctx_assembly_us + splits.ctx_us;
                self.last_frame_timing.ctx_us += ctx_us;
                self.last_frame_timing.lua_us += splits.lua_us;
                self.last_frame_timing.node_us += splits.node_us;
                {
                    let mut renderers = self.lua.registries.renderers.lock().unwrap();
                    renderers.record_success(&renderer_id);
                }
                let state_start = Instant::now();
                if let Some(mut panel_state) = self.lua.panel_state_bare(panel_id) {
                    // A panel that scrolls reports `scroll = { offset, total,
                    // viewport }` (rows; the offset is 0 at the live bottom).
                    // The runtime keeps the offset for its keys and derives the
                    // scroll share for the state table and the scrollbar.
                    let scroll_report = panel_state.get("scroll").and_then(|value| {
                        let report = value.as_object()?;
                        let offset = report.get("offset")?.as_u64()?;
                        let total = report.get("total")?.as_u64()?;
                        let viewport = report.get("viewport")?.as_u64()?;
                        Some((offset, total, viewport))
                    });
                    if let Some((offset, _, _)) = scroll_report {
                        self.surface
                            .scroll_offsets
                            .insert(panel_id.to_string(), offset.min(u16::MAX as u64) as u16);
                    }
                    if panel_id == "transcript" {
                        let report = scroll_report.filter(|&(_, total, viewport)| {
                            total > 0 && viewport > 0 && total > viewport
                        });
                        if report != self.surface.transcript_scroll {
                            self.surface.transcript_scroll = report;
                            self.surface.transcript_scroll_at = Some(Instant::now());
                        }
                        // The share of the way to the top, patched into the
                        // state table per frame. Guard the assignment: dirtying
                        // the snapshot for it would rebuild the transcript's
                        // Lua table on every scroll step.
                        let new_pct = report.map(|(offset, total, viewport)| {
                            offset as f32 / (total - viewport) as f32
                        });
                        if self.snapshot.scroll_pct != new_pct {
                            self.snapshot.set_scroll_pct(new_pct);
                        }
                        // The panel publishes its item_map whole, as a tail
                        // to stitch onto the last one, or not at all when it
                        // is unchanged. Keep our copy in step without
                        // cloning the list on every frame.
                        let update = self.lua.take_item_map_update(panel_id);
                        let prev = self
                            .surface
                            .panel_state
                            .get_mut("transcript")
                            .and_then(|prev| prev.as_object_mut())
                            .and_then(|prev| prev.remove("item_map"));
                        let next = match (update, prev) {
                            (Some(crate::lua::ItemMapUpdate::Full(map)), _) => map,
                            (
                                Some(crate::lua::ItemMapUpdate::Tail { keep, tail }),
                                Some(mut prev),
                            ) if prev.as_array().is_some_and(|items| items.len() >= keep) => {
                                if let Some(items) = prev.as_array_mut() {
                                    items.truncate(keep);
                                    items.extend(tail);
                                }
                                prev
                            }
                            (Some(crate::lua::ItemMapUpdate::Unchanged), prev) => {
                                prev.unwrap_or(serde_json::Value::Null)
                            }
                            // A tail that does not fit our copy: take the whole list.
                            (Some(crate::lua::ItemMapUpdate::Tail { .. }), _) => {
                                self.lua.item_map_full(panel_id)
                            }
                            (None, _) => serde_json::Value::Null,
                        };
                        if !next.is_null()
                            && let Some(obj) = panel_state.as_object_mut()
                        {
                            obj.insert("item_map".to_string(), next);
                        }
                    }
                    self.surface
                        .panel_state
                        .insert(panel_id.to_string(), panel_state);
                    // The transcript resolved a one-shot seek against its rendered
                    // rows. A second jump to the message header would hide the
                    // selected line in a message taller than the viewport.
                    if panel_id == "transcript"
                        && self.surface.panel_state["transcript"]["loading"] != true
                    {
                        self.surface.search_nav.restore = None;
                        if self.surface.search_nav.seek.take().is_some() {
                            self.surface.pending_cursor_visibility = None;
                        }
                    }
                    if panel_id == "transcript"
                        && self.surface.panel_state["transcript"]["loading"] != true
                        && let Some(target) = self.surface.pending_cursor_visibility.take()
                        && self.surface.transcript_cursor.as_ref() == Some(&target)
                    {
                        let before = self
                            .surface
                            .scroll_offsets
                            .get("transcript")
                            .copied()
                            .unwrap_or(0);
                        self.ensure_cursor_visible();
                        let after = self
                            .surface
                            .scroll_offsets
                            .get("transcript")
                            .copied()
                            .unwrap_or(0);
                        if before != after {
                            // This frame's node was built with the old offset.
                            self.lua
                                .registries
                                .effects
                                .push(crate::lua::UiEffect::RequestRedraw);
                        }
                    }
                } else {
                    self.surface.panel_state.remove(panel_id);
                    if panel_id == "transcript" {
                        if self.snapshot.scroll_pct.is_some() {
                            self.snapshot.set_scroll_pct(None);
                        }
                        self.surface.transcript_scroll = None;
                    }
                }
                let state_us = state_start.elapsed().as_micros() as u64;
                self.last_frame_timing.state_us += state_us;

                let store_start = Instant::now();
                self.render_cache.store(panel_id, node.clone());
                self.last_frame_timing.store_us += store_start.elapsed().as_micros() as u64;

                let widget_start = Instant::now();
                let owner = super::win_input::FieldOwner::Panel(panel_id.to_string());
                let (((), cell), _) = super::scroll::scope(
                    &self.lua.registries.scrolls,
                    owner.clone(),
                    false,
                    || {
                        super::win_input::paint_scope(&self.lua.registries.inputs, owner, || {
                            self.render_node_into_floats(frame, rect, node, floats)
                        })
                    },
                );
                // The transcript's scrollbar is Rust-painted, over the panel's
                // rows: one column, no layout change, so the transcript does
                // not re-wrap when the bar appears or hides.
                if panel_id == "transcript" {
                    self.paint_transcript_scrollbar(frame, rect);
                }
                // Not while an approval or a question holds the keys: the
                // card's own cursor stays.
                if let Some(cell) = cell
                    && !self.card_holds_keys()
                    && matches!(
                        self.lua_ui.windows.focus.top(),
                        Some(super::focus_stack::FocusEntry::Panel(p)) if p == panel_id
                    )
                {
                    self.lua_ui.panel_field_cursor = Some(cell);
                }
                let widget_us = widget_start.elapsed().as_micros() as u64;
                self.last_frame_timing.widget_us += widget_us;

                tracing::trace!(
                    target: "rustbucket::tui::draw",
                    panel = panel_id,
                    render_us,
                    ctx_us,
                    lua_us = splits.lua_us,
                    node_us = splits.node_us,
                    widget_us,
                    state_us,
                    "panel rendered"
                );
            }
            Err(e) => {
                {
                    let mut renderers = self.lua.registries.renderers.lock().unwrap();
                    renderers.record_failure(&renderer_id, e.to_string());
                }
                self.surface.panel_state.remove(panel_id);
                if panel_id == "transcript" && self.snapshot.scroll_pct.is_some() {
                    self.snapshot.set_scroll_pct(None);
                }
                self.diagnostics.push(UiDiagnostic {
                    kind: UiDiagnosticKind::RendererError,
                    severity: UiDiagnosticSeverity::Warning,
                    message: format!("renderer '{}': {e}", renderer_id),
                    source: Some(renderer_id.clone()),
                    registry_id: Some(renderer_id.clone()),
                });
                // Use cached node if available, otherwise show error node.
                let fallback = self
                    .render_cache
                    .get(panel_id)
                    .cloned()
                    .unwrap_or_else(|| component_error_node(&renderer_id, &e.to_string()));
                self.render_node_into_floats(frame, rect, fallback, floats);
            }
        }
    }

    fn draw_modal_overlay(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let modal_kind = self
            .surface
            .modal_stack
            .last()
            .map(|s| s.as_str())
            .unwrap_or("");

        let kind = modal_kind.to_string();
        self.draw_empty_modal(frame, area, &kind);
    }

    /// Compute the visible window `[start, end)` for a scrolling list so the
    /// `selected` index stays in view, showing at most `max_visible` items.
    pub(crate) fn scroll_window(
        selected: usize,
        total: usize,
        max_visible: usize,
    ) -> (usize, usize) {
        if total == 0 || max_visible == 0 {
            return (0, 0);
        }
        let visible = max_visible.min(total);
        let start = if selected < visible {
            0
        } else {
            selected + 1 - visible
        }
        .min(total - visible);
        (start, start + visible)
    }

    fn draw_autocomplete_popup(
        &self,
        frame: &mut ratatui::Frame,
        input_rect: Rect,
        items: &[AcItem],
        opened: bool,
    ) {
        use ratatui::text::{Line, Span};
        use ratatui::widgets::{Block, Borders, Clear, List, ListItem};

        if items.is_empty() {
            return;
        }

        // A leading "/" is only meaningful for command-name completion; the
        // icon column carries it for commands now. The query drives the
        // matched-char highlight.
        let query = match self.autocomplete_context() {
            Some(AcContext::Command { query })
            | Some(AcContext::Argument { query, .. })
            | Some(AcContext::Mention { query, .. }) => query,
            None => return,
        };

        // A control character takes a cell that `text::width` does not count,
        // and a description may span lines. Flatten them before measuring, so
        // the columns below are the columns painted.
        let has_control = |s: &str| s.contains(char::is_control);
        let flat = |s: &str| -> String {
            s.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect()
        };
        let flattened: Vec<AcItem>;
        let items = if items.iter().any(|i| {
            has_control(&i.value)
                || has_control(&i.description)
                || i.hint.as_deref().is_some_and(has_control)
        }) {
            flattened = items
                .iter()
                .map(|i| AcItem {
                    value: flat(&i.value),
                    description: flat(&i.description),
                    hint: i.hint.as_deref().map(flat),
                    kind: i.kind,
                    source: i.source.clone(),
                    insert: i.insert.clone(),
                })
                .collect();
            flattened.as_slice()
        } else {
            items
        };

        let options = self
            .lua
            .registries
            .options
            .lock()
            .unwrap()
            .autocomplete
            .clone();
        let view = ac_item_view;

        // The built-in rows size the popup — its width does not move with
        // what a hook drew, so a popup a plugin restyled does not jump as its
        // text changes — and stand in wherever the surface's own draws fall
        // back. They cost no Lua.
        let builtin_rows: Vec<AcRow> = items
            .iter()
            .map(|i| crate::lua::ac_builtin_row(&options, &view(i)))
            .collect();

        let border_size = if options.border == "none" { 0 } else { 2 };
        // Keep the input (and adjacent status line) outside the popup even
        // when the requested side cannot fit it. Prefer a full fit, otherwise
        // use the larger free side and clip the scrolling window, never input.
        let above = input_rect.y.saturating_sub(frame.area().y);
        let below = frame.area().bottom().saturating_sub(input_rect.bottom());
        let wanted = options
            .max_rows
            .min(items.len().min(u16::MAX as usize) as u16)
            + border_size;
        let prefer_below = options.placement == "below";
        let (preferred, other) = if prefer_below {
            (below, above)
        } else {
            (above, below)
        };
        let use_preferred = preferred >= wanted || (other < wanted && preferred >= other);
        let place_below = if use_preferred {
            prefer_below
        } else {
            !prefer_below
        };
        let available = if place_below { below } else { above };
        let rows = usize::from(options.max_rows.min(available.saturating_sub(border_size)));
        if rows == 0 {
            return;
        }
        let selected = self.surface.autocomplete_selected.min(items.len() - 1);
        let (window_start, window_end) = Self::scroll_window(selected, items.len(), rows);

        // The columns the popup draws, in the configured order, with their
        // natural widths over the whole list.
        let marker_width = crate::text::width(&options.selection_marker);
        let columns = options.active_columns();
        let column_width = |column: &str| -> usize {
            builtin_rows
                .iter()
                .map(|row| ac_column_spans(row, column).map_or(0, |spans| ac_spans_width(spans)))
                .max()
                .unwrap_or(0)
        };
        let natural: Vec<usize> = columns
            .iter()
            .map(|column| {
                let natural = column_width(column);
                // A forced name width sets the column, not the popup.
                if *column == "name"
                    && let Some(width) = options.name_width
                {
                    usize::from(width)
                } else {
                    natural
                }
            })
            .collect();
        let content_width = marker_width
            + AC_COLUMN_GAP * columns.len().saturating_sub(1)
            + natural.iter().sum::<usize>();
        let popup_width = (content_width + usize::from(border_size))
            .min(usize::from(options.max_width))
            .min(usize::from(input_rect.width)) as u16;
        let visible_count = window_end - window_start;
        let popup_height = visible_count as u16 + border_size;

        let y = if place_below {
            input_rect.bottom()
        } else {
            input_rect.y.saturating_sub(popup_height)
        };
        let x = input_rect.x;

        // A column can ask for more columns than the terminal has. `Clear`
        // indexes the buffer directly, so keep the rect on screen.
        let popup_rect = Rect {
            x,
            y,
            width: popup_width,
            height: popup_height,
        }
        .intersection(frame.area());
        if popup_rect.is_empty() || popup_rect.width <= border_size {
            return;
        }
        let popup_width = popup_rect.width;
        let inner_width = (popup_width - border_size) as usize;

        super::inspection::region("overlay", "autocomplete", popup_rect);
        frame.render_widget(Clear, popup_rect);

        // Theme-aware styles, resolved and the lock dropped before any Lua
        // runs: a hook that reads `rb.ui.hl` must not meet the same lock.
        let themes = self.lua.registries.themes.lock().unwrap();
        let border_style = if themes.defines("ui.border") {
            themes.to_ratatui_style("ui.border")
        } else {
            themes.to_ratatui_style("ui.autocomplete.border")
        };
        let normal_style = themes.to_ratatui_style("ui.normal");
        let style_of = |group: &str| themes.to_ratatui_style(group);
        let item_style = style_of("ui.autocomplete.item");
        let selected_style = style_of("ui.autocomplete.selected");
        let desc_style = style_of("ui.autocomplete.description");
        let selected_desc_style = style_of("ui.autocomplete.selected.description");
        let match_style = style_of("ui.autocomplete.match");
        let selected_match_style = style_of("ui.autocomplete.selected.match");
        drop(themes);

        // A replacement takes the whole popup: it draws a node in the float
        // this frame (`show` on the frame the popup opened, `update` after),
        // or `false` for no popup at all. When it declines — or fails, its
        // error already reported — the built-in rows draw, not the hooks it
        // replaced: while it stands, its rows are its own.
        if self.lua.ac_replaced() {
            let call = AcPopupCall {
                rev: self.surface.autocomplete_rev,
                items: &items.iter().map(|i| view(i)).collect::<Vec<_>>(),
                selected,
                query: &query,
                anchor: (input_rect.x, input_rect.y),
                width: inner_width as u16,
                opening: opened,
            };
            match self.lua.ac_popup(&call) {
                Some(AcPopupDraw::Node(node)) => {
                    let themes = self.lua.registries.themes.lock().unwrap();
                    super::render_node_into_styled(*node, frame, popup_rect, &themes);
                    return;
                }
                // `false`: the replacement drew no popup, and neither does
                // anything else this frame.
                Some(AcPopupDraw::Nothing) => return,
                None => {}
            }
        }

        // The rows this popup draws: the row hooks' — through the wrapper,
        // which caches one row per distinct item per open and falls back to
        // the built-in row inside the chain — or the built-in rows in Rust,
        // when no hook stands.
        let rows: Vec<AcRow> = if self.lua.ac_rows_live() {
            let call = AcRowsCall {
                items: &items[window_start..window_end]
                    .iter()
                    .map(|i| view(i))
                    .collect::<Vec<_>>(),
                rev: self.surface.autocomplete_rev,
                width: inner_width as u16,
            };
            self.lua
                .ac_rows(&call)
                .unwrap_or_else(|| builtin_rows[window_start..window_end].to_vec())
        } else {
            builtin_rows[window_start..window_end].to_vec()
        };

        // How the inner width splits: the natural widths of the rows as
        // drawn, and when they overrun the popup, the columns beyond the
        // name give way in the order kind, description, hint — the name
        // itself only as the last resort. A column squeezed under four
        // cells cannot say anything and is left out whole; the hint and the
        // name keep a cell for their ellipsis. A hidden row draws nothing
        // and buys no width.
        let drawn_width = |column: &str| -> usize {
            rows.iter()
                .filter(|row| !row.hidden)
                .map(|row| ac_column_spans(row, column).map_or(0, |spans| ac_spans_width(spans)))
                .max()
                .unwrap_or(0)
        };
        let mut widths: Vec<usize> = columns
            .iter()
            .enumerate()
            .map(|(at, column)| {
                if *column == "name" && options.name_width.is_some() {
                    natural[at]
                } else {
                    drawn_width(column)
                }
            })
            .collect();
        let total = |widths: &[usize]| {
            let nonzero = widths.iter().filter(|w| **w > 0).count();
            marker_width + widths.iter().sum::<usize>() + AC_COLUMN_GAP * nonzero.saturating_sub(1)
        };
        for column in ["kind", "description", "hint", "name"] {
            let Some(at) = columns.iter().position(|c| *c == column) else {
                continue;
            };
            while widths[at] > 0 && total(&widths) > inner_width {
                widths[at] -= 1;
            }
            if widths[at] < 4 && !matches!(column, "hint" | "name") {
                widths[at] = 0;
            }
        }

        // The runs a hook drew may name their own groups. The row calls are
        // done, so the registry is locked again for their resolution — no
        // Lua can run here and meet the same lock.
        let themes = self.lua.registries.themes.lock().unwrap();
        let style_of = |group: &str| themes.to_ratatui_style(group);
        let list_rows: Vec<ListItem> = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let is_selected = window_start + i == selected;
                if row.hidden {
                    return ListItem::new(Line::default());
                }
                let (name_style, hl_style, desc_style) = if is_selected {
                    (selected_style, selected_match_style, selected_desc_style)
                } else {
                    (item_style, match_style, desc_style)
                };
                let mut spans: Vec<Span> = Vec::new();
                if marker_width > 0 {
                    spans.push(Span::styled(
                        if is_selected {
                            options.selection_marker.clone()
                        } else {
                            " ".repeat(marker_width)
                        },
                        name_style,
                    ));
                }
                for (at, column) in columns.iter().enumerate() {
                    let width = widths[at];
                    // A column with no width is left out whole, gap included.
                    if width == 0 {
                        continue;
                    }
                    if !spans.is_empty() {
                        spans.push(Span::styled(" ".repeat(AC_COLUMN_GAP), name_style));
                    }
                    let mut column_spans: Vec<Span> = ac_column_spans(row, column)
                        .map(|runs: &Vec<crate::lua::AcSpan>| runs.as_slice())
                        .unwrap_or(&[])
                        .iter()
                        .map(|run| {
                            let base = match run.hl.as_deref() {
                                // A run names its own group: it stands as
                                // drawn, selected or not.
                                Some(hl) => style_of(hl),
                                None => match *column {
                                    "name" => name_style,
                                    "hint" | "description" => desc_style,
                                    "icon" => style_of("ui.autocomplete.icon"),
                                    _ => style_of("ui.autocomplete.kind"),
                                },
                            };
                            Span::styled(run.text.clone(), base)
                        })
                        .collect();
                    // The match overlay is the layout's, over whatever the
                    // row drew in its name column.
                    if *column == "name" && !query.is_empty() {
                        let text: String = column_spans
                            .iter()
                            .map(|span| span.content.to_string())
                            .collect();
                        if let Some((_, matched)) =
                            crate::mention::fuzzy_match_indices(&query, &text)
                        {
                            column_spans = ac_match_overlay(&column_spans, &matched, hl_style);
                        }
                    }
                    let truncated = ac_truncate_spans(column_spans, width);
                    // Pad to the column width so the next column starts at
                    // the same cell on every row.
                    let used: usize = truncated
                        .iter()
                        .map(|span| crate::text::width(span.content.as_ref()))
                        .sum();
                    spans.extend(truncated);
                    if used < width {
                        spans.push(Span::styled(" ".repeat(width - used), name_style));
                    }
                }
                // The selected row carries its background across the whole
                // inner width, the way the kit's List does: the line's own
                // style paints the row, and the spans' styles patch their
                // colors over it, so a description that sets no background
                // keeps the row's.
                let mut line = Line::from(spans);
                if is_selected {
                    line = line.style(selected_style);
                }
                ListItem::new(line)
            })
            .collect();

        let block = Block::default()
            .borders(if border_size == 0 {
                Borders::NONE
            } else {
                Borders::ALL
            })
            .border_type(match options.border.as_str() {
                "plain" => ratatui::widgets::BorderType::Plain,
                "double" => ratatui::widgets::BorderType::Double,
                "thick" => ratatui::widgets::BorderType::Thick,
                _ => ratatui::widgets::BorderType::Rounded,
            })
            .style(normal_style)
            .border_style(border_style);
        let list = List::new(list_rows).block(block);
        frame.render_widget(list, popup_rect);
    }

    /// Render a panel node, deferring any floats it produces into the shared
    /// `floats` list instead of drawing them inline, so floats from every
    /// panel can be ordered by z and drawn once the panel loop finishes.
    fn render_node_into_floats(
        &self,
        frame: &mut ratatui::Frame,
        area: Rect,
        node: RenderNode,
        floats: &mut Vec<super::DeferredFloat>,
    ) {
        let themes = self.lua.registries.themes.lock().unwrap();
        super::render_node_collecting(node, frame, area, &themes, floats);
    }

    /// Node callback IDs to hide this frame because their `when`
    /// predicate returned false. Each predicate is evaluated once (budgeted by
    /// `call_layout_predicate`); an error or timeout fails open, leaving the
    /// panel visible.
    pub(crate) fn when_hidden_panels(&self, layout_id: &str) -> std::collections::BTreeSet<String> {
        let predicates = {
            self.lua
                .registries
                .layouts
                .lock()
                .unwrap()
                .when_callbacks(layout_id)
        };
        let mut hidden = std::collections::BTreeSet::new();
        for (panel_id, callback_id) in predicates {
            let result = if panel_id == callback_id {
                self.lua
                    .call_layout_container_predicate(&callback_id, &self.snapshot)
            } else {
                self.lua.call_layout_predicate(&callback_id, &self.snapshot)
            };
            match result {
                Ok(true) => {}
                Ok(false) => {
                    hidden.insert(callback_id);
                }
                Err(e) => {
                    tracing::debug!(
                        panel = %panel_id,
                        error = %e,
                        "layout when-predicate failed; keeping panel visible"
                    );
                }
            }
        }
        hidden
    }
}
