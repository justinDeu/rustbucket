//! Where a mouse event goes (design R11). A native modal, an open overlay,
//! a question, an approval batch or the autocomplete always keeps it. Then
//! the topmost window under the pointer: the wheel turns a `scroll` node of
//! its own, or reaches its `on_scroll`; a plain click focuses the window and
//! reaches its `on_click`. What no window takes goes to the transcript,
//! which keeps its old behaviour — wheel scrolls, click folds.

use super::*;
use crate::lua::{WinCall, WinMouseEvent, WinMouseKind};
use crate::win_geometry::WinId;
use ratatui::layout::Position;

impl TuiRuntime {
    /// Route one mouse event. True when something consumed it (a redraw is
    /// then due). A callback that quits sets `lua_ui.exit`.
    pub(crate) async fn handle_mouse(
        &mut self,
        mouse: crossterm::event::MouseEvent,
    ) -> Result<bool> {
        self.handle_mouse_burst(mouse, std::future::ready(0)).await
    }

    /// Poll for repeats only once we know the transcript owns the wheel.
    /// Windows, custom handlers and the diagram viewer get individual ticks.
    pub(super) async fn handle_mouse_burst(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        repeats: impl Future<Output = u16>,
    ) -> Result<bool> {
        use crossterm::event::{MouseButton, MouseEventKind};
        if !self.mouse_wanted() || self.transcript_mouse_blocked() {
            self.surface.transcript_selection = None;
            return Ok(false);
        }
        let clear = matches!(
            mouse.kind,
            MouseEventKind::Down(_) | MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
        ) && self
            .surface
            .transcript_selection
            .take()
            .is_some_and(|s| s.anchor != s.end);
        if self.diagrams_open() {
            return self.diagram_mouse(mouse).await;
        }
        // `/inspect` moves its crosshair to whatever the pointer touches.
        if let Some(consumed) = self.inspect_mouse(mouse) {
            return Ok(consumed);
        }
        if let Some(consumed) = self.window_mouse(mouse).await? {
            return Ok(consumed);
        }
        if matches!(
            mouse.kind,
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
        ) && let Some(selection) = self
            .surface
            .transcript_selection
            .as_mut()
            .filter(|s| s.held)
        {
            let area = selection.area;
            selection.end = Position::new(
                mouse.column.clamp(area.left(), area.right() - 1),
                mouse.row.clamp(area.top(), area.bottom() - 1),
            );
            selection.held = matches!(mouse.kind, MouseEventKind::Drag(_));
            selection.copy = !selection.held && selection.end != selection.anchor;
            return Ok(true);
        }
        // No window under the pointer, or one that passed the event on.
        if self.diagram_mouse(mouse).await? {
            return Ok(true);
        }
        if self.transcript_mouse(mouse, repeats).await {
            return Ok(true);
        }
        let pos = Position::new(mouse.column, mouse.row);
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && mouse.modifiers.is_empty()
            && let Some(area) = self
                .surface
                .transcript_mouse_area
                .filter(|r| r.contains(pos))
        {
            self.surface.transcript_selection = Some(crate::state::TranscriptSelection {
                anchor: pos,
                end: pos,
                area,
                scroll: self.surface.transcript_scroll,
                held: true,
                copy: false,
            });
        }
        Ok(clear)
    }

    /// A mouse event over a window: `Some(consumed)` when a window was
    /// under the pointer (it takes the wheel and the plain click), `None`
    /// when none was and the event routes on to the transcript.
    async fn window_mouse(&mut self, mouse: crossterm::event::MouseEvent) -> Result<Option<bool>> {
        use crossterm::event::{MouseButton, MouseEventKind};

        let cell = Position::new(mouse.column, mouse.row);
        let Some(id) = self.lua_ui.windows.topmost_at(cell) else {
            return Ok(None);
        };
        let Some((inner, callbacks)) = self.lua_ui.windows.wins.get(&id).map(|win| {
            (
                win.rects.map(|rects| rects.inner).unwrap_or_default(),
                win.spec.callbacks.clone(),
            )
        }) else {
            return Ok(None);
        };
        let owner = super::win_input::FieldOwner::Win(id);
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                // The last-painted `scroll` region of this window under the
                // pointer takes the wheel; the window's `on_scroll` hears it
                // when none is.
                match self.hit_scroll(&owner, id, cell) {
                    Some(node_id) => {
                        let moved =
                            self.lua
                                .registries
                                .scrolls
                                .lock()
                                .ok()
                                .and_then(|mut scrolls| {
                                    scrolls.wheel(
                                        &owner,
                                        &node_id,
                                        mouse.kind == MouseEventKind::ScrollUp,
                                    )
                                });
                        if moved.is_some() {
                            self.mark_dirty(id);
                        }
                    }
                    None => {
                        let kind = if mouse.kind == MouseEventKind::ScrollUp {
                            WinMouseKind::ScrollUp
                        } else {
                            WinMouseKind::ScrollDown
                        };
                        self.fire_win_mouse(id, inner, cell, callbacks.on_scroll.as_deref(), kind)
                            .await?;
                    }
                }
                Ok(Some(true))
            }
            MouseEventKind::Down(MouseButton::Left) if mouse.modifiers.is_empty() => {
                self.click_focus(id);
                self.fire_win_mouse(
                    id,
                    inner,
                    cell,
                    callbacks.on_click.as_deref(),
                    WinMouseKind::Click,
                )
                .await?;
                Ok(Some(true))
            }
            _ => Ok(None),
        }
    }

    /// The `id` of the newest-painted `scroll` region of window `id` whose
    /// rect covers `cell`.
    fn hit_scroll(
        &self,
        owner: &super::win_input::FieldOwner,
        id: WinId,
        cell: Position,
    ) -> Option<String> {
        let hits = self.lua_ui.windows.wins.get(&id)?.hits.clone();
        let scrolls = self.lua.registries.scrolls.lock().ok()?;
        hits.iter()
            .rev()
            .find(|(node_id, rect)| rect.contains(cell) && scrolls.has(owner, node_id))
            .map(|(node_id, _)| node_id.clone())
    }

    /// A click moves focus to the window it lands in.
    fn click_focus(&mut self, id: WinId) {
        let take = self
            .lua_ui
            .windows
            .wins
            .get(&id)
            .is_some_and(|w| w.spec.focusable && !w.spec.hidden);
        if take && self.lua_ui.windows.focus.top_window() != Some(id) {
            self.lua_ui.windows.focus.push_win(id);
            self.settle_focus();
        }
    }

    /// Call a window's `on_scroll` / `on_click` with the event in the
    /// coordinates of the node under the pointer, and apply what it
    /// returns.
    async fn fire_win_mouse(
        &mut self,
        id: WinId,
        inner: Rect,
        cell: Position,
        callback: Option<&str>,
        kind: WinMouseKind,
    ) -> Result<()> {
        let Some(callback) = callback else {
            return Ok(());
        };
        // The newest-painted node with an `id` under the pointer: the event
        // lands in its coordinates.
        let hit = self.lua_ui.windows.wins.get(&id).and_then(|win| {
            win.hits
                .iter()
                .rev()
                .find(|(_, rect)| rect.contains(cell))
                .cloned()
        });
        let (node_id, origin) = match hit {
            Some((node_id, rect)) => (Some(node_id), rect),
            None => (None, inner),
        };
        let ev = WinMouseEvent {
            node_id,
            row: cell.y.saturating_sub(origin.y),
            col: cell.x.saturating_sub(origin.x),
            kind,
        };
        if let Some((result, _)) = self.call_win(id, callback, WinCall::Mouse(&ev)) {
            self.mark_dirty(id);
            let (control, deferred) = self.apply_command_result(result).await?;
            if control == LoopControl::Exit {
                self.lua_ui.exit = true;
            }
            if let Some(action) = deferred
                && self.dispatch_action(action).await? == LoopControl::Exit
            {
                self.lua_ui.exit = true;
            }
        }
        Ok(())
    }
}

impl TuiRuntime {
    /// Select visible transcript cells after the text pass, before any image
    /// escape sequences. A change of viewport invalidates the coordinates.
    pub(super) fn paint_transcript_selection(&mut self, buffer: &mut ratatui::buffer::Buffer) {
        let Some(mut selection) = self.surface.transcript_selection.take() else {
            return;
        };
        if self.surface.transcript_mouse_area != Some(selection.area)
            || self.surface.transcript_scroll != selection.scroll
            || self.diagrams_open()
            || self.transcript_mouse_blocked()
            || self.focused_window_is_modal()
        {
            return;
        }
        let mut start = selection.anchor;
        let mut end = selection.end;
        if (end.y, end.x) < (start.y, start.x) {
            std::mem::swap(&mut start, &mut end);
        }
        if start != end {
            let mut copied = String::new();
            for y in start.y..=end.y {
                let left = if y == start.y {
                    start.x
                } else {
                    selection.area.left()
                };
                let right = if y == end.y {
                    end.x + 1
                } else {
                    selection.area.right()
                };
                let mut row = String::new();
                let mut x = selection.area.left();
                while x < right {
                    let cell = &mut buffer[(x, y)];
                    let symbol = cell.symbol();
                    let shown = crate::hyperlink::label(symbol).unwrap_or(symbol);
                    let next = x.saturating_add(crate::text::width(shown).max(1) as u16);
                    if next > left {
                        if selection.copy {
                            row.push_str(shown);
                        }
                        cell.set_style(
                            ratatui::style::Style::default()
                                .add_modifier(ratatui::style::Modifier::REVERSED),
                        );
                    }
                    x = next;
                }
                if selection.copy {
                    if y > start.y {
                        copied.push('\n');
                    }
                    copied.push_str(row.trim_end());
                }
            }
            if selection.copy && !copied.trim().is_empty() {
                let copy = self.lua.registries.clipboard.lock().unwrap().clone();
                if !(copy.0)(&copied) {
                    self.failure("Clipboard unavailable");
                }
                selection.copy = false;
            }
        }
        if selection.held || start != end {
            self.surface.transcript_selection = Some(selection);
        }
    }
}
