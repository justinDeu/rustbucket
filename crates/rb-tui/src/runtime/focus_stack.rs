//! One focus stack over the input, the panels and the windows (design 5.2.1).
//!
//! The input is the bottom and is never an entry. Windows are entries in the
//! order they took focus. The stack holds at most one panel entry, and
//! `surface.focus` always names it: the rest of the runtime reads and writes
//! panel focus there, and [`FocusStack::reconcile`] takes up what it wrote.

use crate::win_geometry::WinId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FocusEntry {
    Panel(String),
    Win(WinId),
}

#[derive(Debug, Default)]
pub(super) struct FocusStack {
    entries: Vec<FocusEntry>,
    /// `surface.focus` as the stack last left it.
    panel_seen: Option<String>,
}

impl FocusStack {
    pub fn top(&self) -> Option<&FocusEntry> {
        self.entries.last()
    }

    /// The window on top, when a window is.
    pub fn top_window(&self) -> Option<WinId> {
        match self.entries.last() {
            Some(FocusEntry::Win(id)) => Some(*id),
            _ => None,
        }
    }

    /// The entries from the top down.
    pub fn top_down(&self) -> impl Iterator<Item = &FocusEntry> {
        self.entries.iter().rev()
    }

    /// Put window `id` on top, moving it when it is in the stack already.
    pub fn push_win(&mut self, id: WinId) {
        self.remove_win(id);
        self.entries.push(FocusEntry::Win(id));
    }

    /// Take window `id` out. True when it was in the stack.
    pub fn remove_win(&mut self, id: WinId) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| *e != FocusEntry::Win(id));
        self.entries.len() != before
    }

    /// Put panel `id` on top, in place of any panel entry.
    pub fn push_panel(&mut self, id: String, focus: &mut Option<String>) {
        self.entries.retain(|e| !matches!(e, FocusEntry::Panel(_)));
        self.entries.push(FocusEntry::Panel(id.clone()));
        *focus = Some(id);
        self.panel_seen = focus.clone();
    }

    /// Empty the stack: the keyboard goes back to the input. Windows stay
    /// open, unfocused.
    pub fn clear(&mut self, focus: &mut Option<String>) {
        self.entries.clear();
        *focus = None;
        self.panel_seen = None;
    }

    /// Take up a panel focus the rest of the runtime set in `focus` since the
    /// last call: a new panel goes on top, none takes the panel entry out.
    pub fn reconcile(&mut self, focus: &mut Option<String>) {
        if *focus == self.panel_seen {
            return;
        }
        match focus.clone() {
            Some(id) => self.push_panel(id, focus),
            None => {
                self.entries.retain(|e| !matches!(e, FocusEntry::Panel(_)));
                self.panel_seen = None;
            }
        }
    }

    /// Forget every window entry, for a rebuilt VM.
    pub fn drop_windows(&mut self) {
        self.entries.retain(|e| matches!(e, FocusEntry::Panel(_)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_the_top_returns_to_the_entry_below() {
        let mut stack = FocusStack::default();
        let mut focus = None;
        stack.push_panel("agents".into(), &mut focus);
        stack.push_win(1);
        stack.push_win(2);
        assert_eq!(stack.top_window(), Some(2));
        stack.remove_win(2);
        assert_eq!(stack.top_window(), Some(1));
        stack.remove_win(1);
        assert_eq!(stack.top(), Some(&FocusEntry::Panel("agents".into())));
        assert_eq!(focus.as_deref(), Some("agents"));
    }

    #[test]
    fn a_panel_focus_set_elsewhere_goes_on_top_and_leaving_it_returns_to_the_window() {
        let mut stack = FocusStack::default();
        stack.push_win(7);
        let mut focus = Some("transcript".to_string());
        stack.reconcile(&mut focus);
        assert_eq!(stack.top(), Some(&FocusEntry::Panel("transcript".into())));
        focus = None;
        stack.reconcile(&mut focus);
        assert_eq!(stack.top_window(), Some(7));
    }

    #[test]
    fn pushing_a_window_again_moves_it_to_the_top_once() {
        let mut stack = FocusStack::default();
        stack.push_win(1);
        stack.push_win(2);
        stack.push_win(1);
        assert_eq!(stack.top_down().count(), 2);
        assert_eq!(stack.top_window(), Some(1));
    }

    #[test]
    fn clear_empties_the_stack_and_the_panel_focus() {
        let mut stack = FocusStack::default();
        let mut focus = None;
        stack.push_panel("agents".into(), &mut focus);
        stack.push_win(3);
        stack.clear(&mut focus);
        assert_eq!(stack.top(), None);
        assert_eq!(focus, None);
    }
}
