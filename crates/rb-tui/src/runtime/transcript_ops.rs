use super::*;

impl TuiRuntime {
    /// Follow the live output again: the transcript's offset goes to 0, the
    /// bottom, where it stays pinned as output arrives.
    pub(crate) fn jump_transcript_bottom(&mut self) {
        if let Some(offset) = self.surface.scroll_offsets.get_mut("transcript") {
            *offset = 0;
        }
    }

    /// The key that jumps the transcript to its bottom, as the hint shows it
    /// (`Ctrl+End`): the first binding of `transcript.scroll_bottom` in
    /// insert mode, else in normal mode. `None` when no key is bound to it.
    pub(crate) fn transcript_bottom_key(&self) -> Option<String> {
        let keymaps = self.lua.registries.keymaps.lock().ok()?;
        let bindings = keymaps.bindings();
        ["insert", "normal"].into_iter().find_map(|mode| {
            bindings
                .iter()
                .filter(|b| b.key.mode == mode && b.key.context.is_none())
                .find(|b| {
                    matches!(&b.action, UiAction::Scroll { panel, rows }
                        if panel == "transcript" && *rows == i16::MIN)
                })
                .and_then(|b| match b.key.sequence.0.as_slice() {
                    [chord] => Some(chord.label()),
                    _ => None,
                })
        })
    }

    pub(super) fn transcript_mouse_blocked(&self) -> bool {
        !self.surface.modal_stack.is_empty()
            || self.lua_overlay_open()
            || self.question_open()
            || !self.snapshot.approval.batch.is_empty()
            || !self.compute_autocomplete_items().is_empty()
    }

    /// A mouse event no window took, over the transcript's own area: the
    /// wheel scrolls it, a plain left click folds. True when consumed.
    pub(super) async fn transcript_mouse(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        repeats: impl Future<Output = u16>,
    ) -> bool {
        use crossterm::event::{MouseButton, MouseEventKind};

        let Some(area) = self.surface.transcript_mouse_area else {
            return false;
        };
        let pos = ratatui::layout::Position::new(mouse.column, mouse.row);
        let on_hint = self
            .surface
            .transcript_jump_hint
            .is_some_and(|hint| hint.contains(pos));
        if !area.contains(pos) && !on_hint {
            return false;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let rows = (1 + repeats.await) * 3;
                let offset = self
                    .surface
                    .scroll_offsets
                    .entry("transcript".into())
                    .or_insert(0);
                *offset = if mouse.kind == MouseEventKind::ScrollUp {
                    offset.saturating_add(rows)
                } else {
                    offset.saturating_sub(rows)
                };
                self.surface.transcript_mouse_area = None;
                true
            }
            MouseEventKind::Down(MouseButton::Left) if mouse.modifiers.is_empty() => {
                if on_hint {
                    self.jump_transcript_bottom();
                    self.surface.transcript_jump_hint = None;
                    self.surface.transcript_mouse_area = None;
                    return true;
                }
                let Some(panel) = self.surface.panel_state.get("transcript") else {
                    return false;
                };
                if panel.get("loading").and_then(|v| v.as_bool()) == Some(true) {
                    return false;
                }
                // `leading_rows` is the absolute source row at the top of the
                // painted viewport, including clamping and growth compensation.
                let Some(top) = panel.get("leading_rows").and_then(|v| v.as_u64()) else {
                    return false;
                };
                let row = top.saturating_add(u64::from(mouse.row - area.y));
                let Some(item) =
                    panel
                        .get("item_map")
                        .and_then(|v| v.as_array())
                        .and_then(|items| {
                            items.iter().find(|item| {
                                let start = item.get("start_row").and_then(|v| v.as_u64());
                                let end = item.get("end_row").and_then(|v| v.as_u64());
                                item.get("foldable").and_then(|v| v.as_bool()) == Some(true)
                                    && start
                                        .zip(end)
                                        .is_some_and(|(start, end)| row >= start && row < end)
                            })
                        })
                else {
                    return false;
                };
                let (Some(id), Some(fold)) = (
                    item_field_str(item, "item_id"),
                    item_field_str(item, "fold_id"),
                ) else {
                    return false;
                };
                let open = item.get("open").and_then(|v| v.as_bool()).unwrap_or(false);
                self.surface.transcript_cursor = Some(id);
                self.set_transcript_fold(fold, !open);
                self.surface.transcript_mouse_area = None;
                true
            }
            _ => false,
        }
    }

    /// The transcript item map most recently published by the renderer in
    /// `panel_state["transcript"]["item_map"]`. Each entry is an object with
    /// `item_id`, `foldable`, optional `fold_id`/`fold_type`, the current
    /// effective `open` state, and `start_row`/`end_row`. Empty when nothing
    /// has rendered yet.
    /// 1-based position of the navigation cursor and the total navigable item
    /// count, derived from the last-published item map. `index` is `None` when
    /// no cursor is set. Used by the statusline to show "3/12".
    pub(crate) fn transcript_nav_position(&self) -> (Option<usize>, usize) {
        // Borrow the published item_map in place rather than cloning it: this
        // runs on the draw path and the map holds one entry per transcript
        // item, so a clone here is O(#items) of wasted work every frame.
        let items = self
            .surface
            .panel_state
            .get("transcript")
            .and_then(|state| state.get("item_map"))
            .and_then(|map| map.as_array());
        let count = items.map(|items| items.len()).unwrap_or(0);
        let index = self
            .surface
            .transcript_cursor
            .as_deref()
            .zip(items)
            .and_then(|(cur, items)| items.iter().position(|e| item_id_is(e, cur)).map(|i| i + 1));
        (index, count)
    }

    /// The published item map, borrowed. Empty when nothing has rendered.
    pub(crate) fn transcript_item_map(&self) -> &[serde_json::Value] {
        self.surface
            .panel_state
            .get("transcript")
            .and_then(|v| v.get("item_map"))
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Flip the thinking display. Folds set block by block are dropped, so
    /// every block, those in view and those that stream in later, follows
    /// the flip.
    pub(crate) fn toggle_thinking(&mut self) {
        self.restore_preview_fold();
        let thinking: Vec<String> = self
            .transcript_item_map()
            .iter()
            .filter(|e| e.get("fold_type").and_then(|v| v.as_str()) == Some("thinking"))
            .filter_map(|e| item_field_str(e, "fold_id"))
            .collect();
        for fid in thinking {
            self.surface.folds.remove(&fid);
        }
        self.surface.thinking_flipped = !self.surface.thinking_flipped;
        self.refresh_search_scope();
    }

    /// A manual fold change takes precedence over temporary search previews.
    pub(super) fn set_transcript_fold(&mut self, id: String, open: bool) {
        if self
            .surface
            .search_nav
            .preview_fold
            .as_ref()
            .is_some_and(|(key, _)| *key == id)
        {
            self.surface.search_nav.preview_fold = None;
        }
        self.surface.folds.insert(id, open);
        if !self.surface.search_nav.include_collapsed
            && (self.surface.search_query.is_some() || !self.surface.search_input.is_empty())
        {
            // The same numerical hit can now refer to a different block.
            self.surface.current_match_idx = None;
            self.search_cache = SearchCache::default();
        }
    }

    pub(super) fn toggle_search_thinking(&mut self) {
        self.surface.search_nav.include_collapsed = !self.surface.search_nav.include_collapsed;
        self.refresh_search_scope();
    }

    fn refresh_search_scope(&mut self) {
        self.restore_preview_fold();
        self.search_cache = SearchCache::default();
        if self.surface.mode == "search" || self.surface.search_query.is_some() {
            self.search_input_changed();
        }
    }

    fn thinking_filter(&self) -> impl Fn(&str, usize) -> bool + '_ {
        let open = self
            .lua
            .registries
            .options
            .lock()
            .is_ok_and(|o| o.transcript.thinking_open)
            ^ self.surface.thinking_flipped;
        move |message, index| {
            self.surface.search_nav.include_collapsed
                || self
                    .surface
                    .folds
                    .get(&format!("{message}:{}", index + 1))
                    .copied()
                    .unwrap_or(open)
        }
    }

    /// Scroll the transcript so the item under the navigation cursor is
    /// visible. The transcript viewport is BOTTOM-anchored: `offset` is the
    /// distance from the bottom (0 = pinned to the newest row), and the
    /// visible window of the `rows` array is `[total - visible - offset, ..)`
    /// (see `viewport::fixed_height_window`). Best-effort; a no-op when the
    /// needed panel_state (`total_rows`, `viewport_height`, item rows) is
    /// missing.
    pub(crate) fn ensure_cursor_visible(&mut self) {
        self.surface.pending_cursor_visibility = None;
        let Some(cursor) = self.surface.transcript_cursor.clone() else {
            return;
        };
        let panel = self.surface.panel_state.get("transcript");
        if panel
            .and_then(|v| v.get("loading"))
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            self.surface.pending_cursor_visibility = Some(cursor);
            return;
        }
        let total = panel
            .and_then(|v| v.get("total_rows"))
            .and_then(|v| v.as_u64());
        let height = panel
            .and_then(|v| v.get("viewport_height"))
            .and_then(|v| v.as_u64());
        let rows = self
            .transcript_item_map()
            .iter()
            .find(|e| item_id_is(e, &cursor))
            .map(|entry| {
                (
                    entry.get("start_row").and_then(|v| v.as_u64()),
                    entry.get("end_row").and_then(|v| v.as_u64()),
                )
            });
        let (Some(total), Some(height), Some((Some(start), Some(end)))) = (total, height, rows)
        else {
            return;
        };
        if total == 0 || height == 0 {
            return;
        }
        let visible = height.min(total);
        let max_offset = total - visible;
        // The offset that places `src_top` at row `t`: total - visible - t.
        let off_for_top = |t: u64| (total - visible).saturating_sub(t);
        let offset = self
            .surface
            .scroll_offsets
            .entry("transcript".to_string())
            .or_insert(0);
        let cur = (*offset as u64).min(max_offset);
        let src_top = (total - visible).saturating_sub(cur);
        let desired = if end.saturating_sub(start) >= visible {
            // Taller than the viewport: align its top so the header and fold
            // affordance are on screen.
            off_for_top(start)
        } else if start < src_top {
            // Starts above the window: scroll up (raise offset) to its top.
            off_for_top(start)
        } else if end > src_top + visible {
            // Ends below the window: scroll down (lower offset) so its last row
            // sits at the viewport bottom (src_top = end - visible).
            off_for_top(end.saturating_sub(visible))
        } else {
            cur
        };
        *offset = desired.min(max_offset) as u16;
    }

    /// True when the agent is mid-turn (streaming text/thinking,
    /// running tools, or waiting on the provider's first byte). Used
    /// by both `handle_cancel_or_exit` and the Esc-cancel handler.
    pub(crate) fn is_agent_running(&self) -> bool {
        !self.snapshot.transcript.streaming.text.is_empty()
            || !self.snapshot.transcript.streaming.thinking.is_empty()
            || !self.snapshot.transcript.streaming.tool_uses.is_empty()
            || self.snapshot.transcript.streaming.waiting
            || self.snapshot.transcript.streaming.tools_executing
            || self.surface.waiting_since.is_some()
    }

    /// Copy the full text of the last assistant message to the clipboard.
    pub(crate) fn do_copy_last_assistant_message(&mut self) {
        use rb_ipc::Role;

        let last_assistant = self
            .snapshot
            .transcript
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant);

        match last_assistant {
            Some(msg) => {
                let text = clipboard::extract_message_text(msg);
                if text.is_empty() {
                    self.snapshot.daemon.status =
                        "No text content in last assistant message".to_string();
                    return;
                }
                match clipboard::copy_to_clipboard(&text) {
                    Ok(()) => {
                        let lines = text.lines().count();
                        let chars = text.len();
                        self.snapshot.daemon.status = format!(
                            "Copied assistant message ({} lines, {} chars)",
                            lines, chars
                        );
                    }
                    Err(e) => {
                        self.snapshot.daemon.status = format!("Copy failed: {e}");
                    }
                }
            }
            None => {
                self.snapshot.daemon.status = "No assistant message to copy".to_string();
            }
        }
    }

    /// Copy a specific code block by index from the last assistant message.
    pub(crate) fn do_copy_code_block(&mut self, index: usize) {
        use rb_ipc::Role;

        let last_assistant = self
            .snapshot
            .transcript
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant);

        match last_assistant {
            Some(msg) => {
                let text = clipboard::extract_message_text(msg);
                let blocks = clipboard::extract_code_blocks(&text);
                match blocks.get(index) {
                    Some((lang, code)) => match clipboard::copy_to_clipboard(code) {
                        Ok(()) => {
                            let label = if lang.is_empty() {
                                "code block".to_string()
                            } else {
                                format!("{lang} code block")
                            };
                            self.snapshot.daemon.status =
                                format!("Copied {} ({} lines)", label, code.lines().count());
                        }
                        Err(e) => {
                            self.snapshot.daemon.status = format!("Copy failed: {e}");
                        }
                    },
                    None => {
                        self.snapshot.daemon.status =
                            format!("No code block #{index} (found {} blocks)", blocks.len());
                    }
                }
            }
            None => {
                self.snapshot.daemon.status = "No assistant message to copy from".to_string();
            }
        }
    }

    /// Enter code-block selection mode: extract code blocks from the last
    /// assistant message and switch to "codeblock" mode for navigation.
    pub(crate) fn do_enter_code_block_mode(&mut self) {
        use crate::state::CodeBlockSelection;
        use rb_ipc::Role;

        let last_assistant = self
            .snapshot
            .transcript
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant);

        match last_assistant {
            Some(msg) => {
                let text = clipboard::extract_message_text(msg);
                let blocks = clipboard::extract_code_blocks(&text);
                if blocks.is_empty() {
                    self.snapshot.daemon.status =
                        "No code blocks in last assistant message".to_string();
                    return;
                }
                self.surface.mode_before_approval = Some(std::mem::take(&mut self.surface.mode));
                self.surface.mode = "codeblock".to_string();
                self.surface.code_block_selection = Some(CodeBlockSelection {
                    blocks,
                    highlight_index: 0,
                });
                let count = self
                    .surface
                    .code_block_selection
                    .as_ref()
                    .unwrap()
                    .blocks
                    .len();
                self.snapshot.daemon.status = format!(
                    "Code block mode: {} blocks, Up/Down to select, Enter to copy",
                    count
                );
            }
            None => {
                self.snapshot.daemon.status = "No assistant message to copy from".to_string();
            }
        }
    }

    /// The action bound to `key` alone in keymap `mode`, for the modes that
    /// own every key (search, code-block selection). A key opens no sequence
    /// there: a pending prefix would swallow a character meant for the query.
    fn modal_key_action(&self, mode: &str, key: KeyEvent) -> Option<UiAction> {
        let chord = key_event_to_chord(key)?;
        let keymaps = self.lua.registries.keymaps.lock().unwrap();
        let context = self.surface.focus.as_deref();
        let resolve =
            |chord: &KeyChord| match keymaps.resolve(mode, context, std::slice::from_ref(chord)) {
                KeyResolution::Match(binding) => Some(binding.action),
                _ => None,
            };
        if let Some(action) = resolve(&chord) {
            return Some(action);
        }
        // The handlers these modes replaced matched the key and ignored the
        // modifiers: Shift+Enter commits a search, Ctrl+Backspace deletes, and
        // a code block key works with any modifier held. A chord with
        // modifiers and no binding of its own retries without them for those
        // keys. A printable key with a modifier is not retried in search: it
        // types, as it did.
        let bare = KeyChord {
            ctrl: false,
            alt: false,
            shift: false,
            ..chord.clone()
        };
        if bare == chord {
            return None;
        }
        let retried =
            mode == "codeblock" || matches!(chord.key.as_str(), "esc" | "enter" | "backspace");
        retried.then(|| resolve(&bare)).flatten()
    }

    /// Handle key events while in code-block selection mode. The keys come
    /// from the `codeblock` keymap mode (`codeblock.prev`, `codeblock.next`,
    /// `codeblock.copy`, `codeblock.cancel`); any other key does nothing.
    pub(crate) async fn handle_codeblock_key(&mut self, key: KeyEvent) -> Result<LoopControl> {
        match self.modal_key_action("codeblock", key) {
            Some(action) => self.dispatch_action(action).await,
            None => Ok(LoopControl::Continue),
        }
    }

    /// Move the code-block highlight by `delta`, stopping at either end.
    pub(crate) fn move_code_block(&mut self, delta: i32) {
        if self.surface.mode != "codeblock" {
            return;
        }
        if let Some(ref mut sel) = self.surface.code_block_selection {
            let last = sel.blocks.len().saturating_sub(1) as i64;
            sel.highlight_index =
                (sel.highlight_index as i64 + delta as i64).clamp(0, last) as usize;
            self.snapshot.daemon.status = format!(
                "Block {}/{}: {}",
                sel.highlight_index + 1,
                sel.blocks.len(),
                sel.blocks[sel.highlight_index].0.clone()
            );
        }
    }

    /// Leave code-block mode for the mode it came from.
    fn leave_code_block_mode(&mut self) {
        let prev_mode = self
            .surface
            .mode_before_approval
            .take()
            .unwrap_or_else(|| "insert".to_string());
        self.surface.code_block_selection = None;
        self.surface.mode = prev_mode;
    }

    /// Copy the highlighted code block and leave the mode.
    pub(crate) fn copy_highlighted_code_block(&mut self) {
        if self.surface.mode != "codeblock" {
            return;
        }
        let idx = self
            .surface
            .code_block_selection
            .as_ref()
            .map(|s| s.highlight_index)
            .unwrap_or(0);
        self.leave_code_block_mode();
        self.do_copy_code_block(idx);
    }

    /// Leave code-block mode without copying.
    pub(crate) fn cancel_code_block_mode(&mut self) {
        if self.surface.mode != "codeblock" {
            return;
        }
        self.leave_code_block_mode();
        self.snapshot.daemon.status = "Code block selection cancelled".to_string();
    }

    /// Search uses a separate input buffer. Capture the viewport before
    /// changing the composer height, so Escape can undo live previews.
    pub(super) fn enter_search(&mut self, reverse: bool) {
        if self.surface.mode != "insert" {
            return;
        }
        self.clear_search();
        let offset = self.surface.scroll_offsets.get("transcript").copied();
        let anchor = self
            .surface
            .panel_state
            .get("transcript")
            .filter(|_| offset.unwrap_or_default() > 0)
            .and_then(|panel| {
                Some(crate::state::SearchAnchor {
                    id: panel["top_id"].as_str()?.to_owned(),
                    row: panel["top_row"].as_u64()?,
                })
            });
        self.surface.search_nav.origin = Some(crate::state::SearchOrigin {
            cursor: self.surface.transcript_cursor.clone(),
            offset,
            anchor,
        });
        self.surface.search_nav.reverse = reverse;
        self.surface.search_nav.include_collapsed = self
            .lua
            .registries
            .options
            .lock()
            .is_ok_and(|o| o.transcript.search_collapsed_thinking);
        self.surface.mode = "search".into();
    }

    /// The search keymap owns navigation and editing. Printable keys that
    /// have no binding append to the query, leaving the draft untouched.
    pub(crate) async fn handle_search_key(&mut self, key: KeyEvent) -> Result<LoopControl> {
        if let Some(action) = self.modal_key_action("search", key) {
            return self.dispatch_action(action).await;
        }
        if let KeyCode::Char(c) = key.code
            && !key.modifiers.contains(KeyModifiers::CONTROL)
        {
            // Control chords never sneak into the query as a control character.
            self.surface.search_input.push(typed_char(c, key.modifiers));
            self.search_input_changed();
        }
        Ok(LoopControl::Continue)
    }

    fn restore_preview_fold(&mut self) {
        if let Some((id, previous)) = self.surface.search_nav.preview_fold.take() {
            if let Some(open) = previous {
                self.surface.folds.insert(id, open);
            } else {
                self.surface.folds.remove(&id);
            }
        }
    }

    fn restore_search_origin(&mut self) {
        self.restore_preview_fold();
        self.surface.search_nav.seek = None;
        self.surface.pending_cursor_visibility = None;
        if let Some(origin) = self.surface.search_nav.origin.as_ref() {
            self.surface.transcript_cursor.clone_from(&origin.cursor);
            if let Some(offset) = origin.offset {
                self.surface
                    .scroll_offsets
                    .insert("transcript".into(), offset);
            } else {
                self.surface.scroll_offsets.remove("transcript");
            }
            self.surface.search_nav.restore.clone_from(&origin.anchor);
        }
    }

    pub(crate) fn search_cancel(&mut self) {
        if self.surface.mode != "search" {
            return;
        }
        self.restore_search_origin();
        let restore = self.surface.search_nav.restore.take();
        self.clear_search();
        self.surface.search_nav.restore = restore;
        self.surface.mode = "insert".into();
    }

    /// Accept the preview, including any navigation done while typing.
    pub(crate) fn search_commit(&mut self) {
        if self.surface.mode != "search" {
            return;
        }
        if self.surface.search_input.is_empty() {
            self.search_cancel();
            return;
        }
        self.surface.search_query = Some(std::mem::take(&mut self.surface.search_input));
        self.recompute_search_matches();
        self.surface.mode = "normal".into();
        self.surface.focus = Some("transcript".into());
        self.surface.search_nav.origin = None;
        self.surface.search_nav.older_pending = false;
        self.show_search_match();
    }

    pub(crate) fn search_delete_char(&mut self) {
        if self.surface.mode == "search" && self.surface.search_input.pop().is_some() {
            self.search_input_changed();
        }
    }

    /// Refining a query starts at its newest (or oldest) match again.
    /// A page arriving or a streaming update never restarts the search.
    pub(super) fn search_input_changed(&mut self) {
        self.surface.current_match_idx = None;
        self.surface.search_nav.older_pending = false;
        self.recompute_search_matches();
        if self.surface.current_match_idx.is_none() {
            self.restore_search_origin();
        }
    }

    pub(super) fn clear_search(&mut self) {
        self.restore_preview_fold();
        self.surface.search_nav = Default::default();
        self.search_cache = SearchCache::default();
        self.surface.pending_cursor_visibility = None;
        self.surface.search_input.clear();
        self.surface.search_query = None;
        self.surface.search_matches.clear();
        self.surface.current_match_idx = None;
    }

    /// Reuse the unchanged prefix. The panel only needs the set of messages
    /// to decorate, even for a query matching thousands of times per message.
    fn update_search_matches(&mut self, query: &str) {
        use rb_client::view::search::extend_visible_search_matches;
        // A child's stream does not mark the parent's serialization.
        let generation = self.snapshot.observation.is_none().then(|| {
            self.snapshot.serialized();
            self.snapshot.generation()
        });
        let cache = &self.search_cache;
        if generation.is_some() && cache.query == query && cache.generation == generation {
            return;
        }
        let kept = (generation.is_some() && cache.query == query)
            .then(|| self.snapshot.previous())
            .flatten()
            .filter(|previous| Some(previous.generation) == cache.generation)
            .map(|previous| previous.messages_kept)
            .unwrap_or(0);
        let hits = extend_visible_search_matches(
            &self.snapshot.displayed_transcript().messages,
            query,
            kept,
            &self.surface.search_matches,
            self.thinking_filter(),
        );
        let messages = hits.chunk_by(|a, b| a == b).map(|group| group[0]).collect();
        self.surface.search_matches = hits;
        self.search_cache = SearchCache {
            query: query.to_string(),
            generation,
            messages,
        };
    }

    /// Message index and zero-based occurrence in that message.
    fn selected_hit(&self) -> Option<(usize, usize)> {
        let at = self.surface.current_match_idx?;
        let hits = &self.surface.search_matches;
        let message = *hits.get(at)?;
        Some((message, at - hits.partition_point(|&index| index < message)))
    }

    /// Shared by live frames and headless panel renders. Block and occurrence
    /// are one-based for Lua. Existing message and cursor indices are zero-based.
    pub(super) fn search_panel_ctx(&self) -> serde_json::Value {
        let nav = &self.surface.search_nav;
        let hit = self.selected_hit();
        serde_json::json!({
            "mode": self.surface.mode == "search",
            "reverse": nav.reverse,
            "include_collapsed": nav.include_collapsed,
            "earlier": self.snapshot.displayed_transcript().earlier,
            "seek": nav.seek.is_some() && nav.seek == self.surface.transcript_cursor,
            "restore": nav.restore,
            "input": self.surface.search_input,
            "query": self.surface.search_query,
            "matches": self.search_cache.messages,
            "match_count": self.surface.search_matches.len(),
            "current": self.surface.current_match_idx,
            "current_message": hit.map(|(message, _)| message),
            "occurrence": hit.map(|(_, position)| position + 1),
            "block": nav.block_hit.map(|(block, _)| block + 1),
            "block_occurrence": nav.block_hit.map(|(_, position)| position + 1),
        })
    }

    /// Recompute `search_matches` from the committed query when one is active,
    /// otherwise from the in-progress `search_input`. An empty query yields no
    /// matches and clears `current_match_idx`.
    pub(crate) fn recompute_search_matches(&mut self) {
        let query = self
            .surface
            .search_query
            .clone()
            .unwrap_or_else(|| self.surface.search_input.clone());
        // A search is over the whole conversation: the messages before the
        // ones the transcript holds are asked for, and searched when they
        // come.
        if !query.is_empty() && self.snapshot.displayed_transcript().earlier > 0 {
            self.lua
                .registries
                .effects
                .push(crate::lua::UiEffect::LoadEarlier);
        }
        self.update_search_matches(&query);
        let prior = self.surface.current_match_idx;
        self.surface.current_match_idx =
            self.surface
                .search_matches
                .len()
                .checked_sub(1)
                .map(|last| {
                    prior
                        .map(|cur| cur.min(last))
                        .unwrap_or(if self.surface.search_nav.reverse {
                            last
                        } else {
                            0
                        })
                });
        if self.surface.current_match_idx.is_none() {
            self.surface.search_nav.block_hit = None;
            self.restore_preview_fold();
        } else if prior != self.surface.current_match_idx {
            self.show_search_match();
        }
    }

    /// A prepended page shifts the selected message. Keep that message,
    /// or finish a pending step backwards once an older hit is loaded.
    pub(crate) fn keep_current_match(&mut self, added: usize) {
        if self.surface.search_query.is_none() && self.surface.search_input.is_empty() {
            return;
        }
        let current = self.selected_hit();
        self.recompute_search_matches();
        if let Some((before, occurrence)) = current {
            let message = before + added;
            let hits = &self.surface.search_matches;
            let at = hits.partition_point(|&index| index < message) + occurrence;
            if hits.get(at) != Some(&message) {
                return;
            }
            self.surface.current_match_idx = Some(at);
            if self.surface.search_nav.older_pending {
                self.goto_search_match(-1);
            }
        }
    }

    /// Move through messages in chronological order. Do not wrap to the
    /// newest match before the older pages have had a chance to arrive.
    pub(crate) fn goto_search_match(&mut self, delta: i64) {
        if self.surface.search_matches.is_empty()
            || (self.surface.search_query.is_none() && self.surface.search_input.is_empty())
        {
            return;
        }
        let len = self.surface.search_matches.len();
        let cur = self.surface.current_match_idx.unwrap_or(0);
        self.surface.search_nav.older_pending =
            cur == 0 && delta < 0 && self.snapshot.displayed_transcript().earlier > 0;
        if self.surface.search_nav.older_pending {
            self.lua
                .registries
                .effects
                .push(crate::lua::UiEffect::LoadEarlier);
            return;
        }
        self.surface.current_match_idx = Some((cur as i64 + delta).rem_euclid(len as i64) as usize);
        self.show_search_match();
    }

    /// Keep the navigation cursor on the same item the panel will reveal.
    /// Tool results live inside their call, and thinking inside its fold.
    fn show_search_match(&mut self) {
        use rb_ipc::ContentBlock;
        self.restore_preview_fold();
        let Some((idx, occurrence)) = self.selected_hit() else {
            return;
        };
        let Some(msg) = self.snapshot.displayed_transcript().messages.get(idx) else {
            return;
        };
        let query = self
            .surface
            .search_query
            .as_deref()
            .unwrap_or(&self.surface.search_input);
        let hit =
            rb_client::view::search::search_block(msg, query, occurrence, self.thinking_filter());
        self.surface.search_nav.block_hit = hit;
        let fold = hit.and_then(|(i, _)| match &msg.content[i] {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            ContentBlock::Thinking { .. } => Some(format!("{}:{}", msg.id, i + 1)),
            _ => None,
        });
        let cursor = fold.clone().unwrap_or_else(|| msg.id.clone());
        if let Some(id) = fold {
            let prior = self.surface.folds.insert(id.clone(), true);
            self.surface.search_nav.preview_fold = Some((id, prior));
        }
        self.surface.search_nav.restore = None;
        self.surface.search_nav.seek = Some(cursor.clone());
        self.surface.transcript_cursor = Some(cursor);
        self.ensure_cursor_visible();
    }
}

/// See [`TuiRuntime::update_search_matches`].
#[derive(Default)]
pub(crate) struct SearchCache {
    query: String,
    generation: Option<u64>,
    messages: Vec<usize>,
}
