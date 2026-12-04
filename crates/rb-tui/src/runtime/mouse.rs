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
        if !self.mouse_wanted() || self.transcript_mouse_blocked() {
            return Ok(false);
        }
        // `/inspect` moves its crosshair to whatever the pointer touches.
        if let Some(consumed) = self.inspect_mouse(mouse) {
            return Ok(consumed);
        }
        if let Some(consumed) = self.window_mouse(mouse).await? {
            return Ok(consumed);
        }
        // No window under the pointer, or one that passed the event on.
        Ok(self.transcript_mouse(mouse))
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
