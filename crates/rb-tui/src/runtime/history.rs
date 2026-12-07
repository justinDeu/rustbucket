//! What the client does around a rewind or a fork. The picker is Lua; the
//! request it sends is an ordinary command result. The client notes what the
//! request asks so the prompt of the cut turn can go back in the input box
//! when the daemon answers.

use super::*;

impl TuiRuntime {
    /// A `RewindSession` or `ForkSession` is about to go out: remember the
    /// prompt of its turn, from the list the daemon sent, and for a fork
    /// that the copy should open when it exists.
    pub(crate) fn note_history_request(&mut self, req: &ClientRequest) {
        let message_id = match req {
            ClientRequest::RewindSession { message_id, .. } => Some(message_id.as_str()),
            ClientRequest::ForkSession { message_id, .. } => message_id.as_deref(),
            _ => return,
        };
        let turn = message_id.and_then(|id| {
            self.snapshot
                .history
                .turns
                .iter()
                .find(|turn| turn.message_id == id)
        });
        self.surface.turns.restore_prompt = turn.map(|turn| turn.prompt.clone());
        self.surface.turns.restore_images =
            turn.map(|turn| turn.images.clone()).unwrap_or_default();
        if matches!(req, ClientRequest::ForkSession { .. }) {
            self.surface.turns.awaiting_fork = true;
        }
    }

    /// The daemon cut the session back. What the terminal keeps of the old
    /// transcript goes, and the prompt of the turn that was cut goes back in
    /// the input box.
    pub(crate) fn after_rewind(&mut self) {
        self.surface.transcript_cursor = None;
        self.surface.search_query = None;
        self.surface.search_matches.clear();
        self.surface.current_match_idx = None;
        self.surface.scroll_offsets.remove("transcript");
        self.render_cache = PanelRenderCache::new();
        let images = std::mem::take(&mut self.surface.turns.restore_images);
        if let Some(prompt) = self.surface.turns.restore_prompt.take() {
            // The box is overwritten, so the pictures waiting in it go too:
            // one left behind would go out under a chip of the prompt.
            self.surface.attachments.clear();
            let prompt = self.restore_message(&prompt, &images);
            self.surface.input.cursor = prompt.len();
            self.surface.input.text = prompt;
        }
    }

    /// The daemon refused a rewind or a fork: nothing waits on it any more.
    pub(crate) fn history_refused(&mut self) {
        self.surface.turns.restore_prompt = None;
        self.surface.turns.restore_images.clear();
        self.surface.turns.awaiting_fork = false;
    }

    /// The daemon made the copy: open it in this client.
    pub(crate) async fn finish_fork(&mut self, session_id: String) -> Result<()> {
        if !std::mem::take(&mut self.surface.turns.awaiting_fork) {
            return Ok(());
        }
        let prompt = self.surface.turns.restore_prompt.take();
        let images = std::mem::take(&mut self.surface.turns.restore_images);
        // The prompt stays with the user when the copy does not open.
        self.switch_session(session_id, false).await?;
        if let Some(prompt) = prompt {
            let prompt = self.restore_message(&prompt, &images);
            // Messages that came back from the old session's queue stay
            // below the prompt of the turn.
            let kept = std::mem::take(&mut self.surface.input.text);
            self.surface.input.text = if kept.is_empty() {
                prompt
            } else {
                format!("{prompt}\n{kept}")
            };
            self.surface.input.cursor = self.surface.input.text.len();
        }
        Ok(())
    }
}
