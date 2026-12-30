use super::autocomplete::ArgPosition;
use super::*;

/// The Lua action that opens a picker over the values of a required
/// argument the typed line left out.
const ARG_PICKER_ACTION: &str = "command.arg_picker";

/// How the user answered the approval card.
enum Answer {
    /// Yes or no, for this call, the session or for the project.
    Plain {
        approved: bool,
        scope: rb_ipc::ApprovalScope,
    },
    /// Yes, once, with words for the model on this card.
    Comment { comment: String },
    /// No, with the reason the model reads as the call's result.
    Deny { reason: String },
    /// Yes, standing: the grant the always line showed.
    Always {
        scope: rb_ipc::ApprovalScope,
        breadth: Option<rb_ipc::GrantBreadth>,
    },
    /// An option of the card, by position, with the feedback typed for it.
    Choice {
        index: usize,
        feedback: Option<String>,
    },
}

impl TuiRuntime {
    /// Leave the child's view for the parent's. The parent's draft comes
    /// back, and the daemon stops the watch.
    pub(crate) async fn leave_child_observation(&mut self) -> Result<()> {
        if let Some(observation) = self.snapshot.observation.take() {
            self.reset_chord();
            // The panel that opened this view still owns the keys. Typing,
            // leaving the panel or hiding it hands focus back to the input.
            if let Some(history) = self.surface.input.history.take_submitted() {
                self.surface
                    .child_histories
                    .insert(observation.child_session_id, history);
            }
            self.restore_parent_draft();
            self.snapshot.observation_live_output.clear();
            self.surface.scroll_offsets.clear();
            self.render_cache = PanelRenderCache::new();
            if self.link_connected() {
                self.client
                    .send(ClientRequest::UnwatchChild {
                        observer_id: observation.observer_id,
                    })
                    .await?;
            }
        }
        Ok(())
    }

    /// From a child's view, the view of the agent above it: its parent's
    /// when that is a child too, else the main session's.
    pub(crate) async fn go_up_a_level(&mut self) -> Result<()> {
        let parent = self.snapshot.viewed_parent_child();
        self.leave_child_observation().await?;
        if let Some(parent) = parent {
            self.begin_child_observation(parent).await?;
        }
        Ok(())
    }

    /// Switch the view to the child `child_session_id`, running or
    /// finished: its transcript fills the view and the input talks to it.
    /// The main session's draft waits for the way back.
    pub(crate) async fn begin_child_observation(&mut self, child_session_id: String) -> Result<()> {
        if self.snapshot.session_id.is_none() {
            return Ok(());
        }
        self.surface.parent_draft = Some(std::mem::take(&mut self.surface.input));
        self.surface.input.history = self
            .surface
            .child_histories
            .remove(&child_session_id)
            .unwrap_or_default();
        self.surface.autocomplete_selected = 0;
        self.surface.autocomplete_dismissed = None;
        self.watch_child(child_session_id.clone()).await?;
        self.restore_rejected_submissions();
        self.retry_submissions_for(&child_session_id).await;
        Ok(())
    }

    /// Ask the daemon for the child's stream under a new watch, and start
    /// its view over. The input is left as it is.
    async fn watch_child(&mut self, child_session_id: String) -> Result<()> {
        let Some(parent_session_id) = self.snapshot.session_id.clone() else {
            return Ok(());
        };
        let observer_id = uuid::Uuid::new_v4().to_string();
        self.snapshot
            .begin_observation(observer_id.clone(), child_session_id.clone());
        self.snapshot.observation_live_output.clear();
        self.client
            .send(ClientRequest::WatchChild {
                observer_id,
                parent_session_id,
                child_session_id,
            })
            .await?;
        self.surface.scroll_offsets.clear();
        self.render_cache = PanelRenderCache::new();
        Ok(())
    }

    /// The child on screen runs again (a resume, the user's or its parent
    /// agent's) while its view shows the end of an earlier run: watch the
    /// new run. The draft typed in the view stays.
    pub(crate) async fn follow_resumed_child(&mut self) -> Result<()> {
        let Some(observation) = self.snapshot.observation.as_ref() else {
            return Ok(());
        };
        if !observation.ended || !self.link_connected() {
            return Ok(());
        }
        let old = observation.observer_id.clone();
        let child = observation.child_session_id.clone();
        self.client
            .send(ClientRequest::UnwatchChild { observer_id: old })
            .await?;
        self.watch_child(child).await
    }

    /// Give the input back to the main session, with the draft it had.
    pub(crate) fn restore_parent_draft(&mut self) {
        if let Some(draft) = self.surface.parent_draft.take() {
            self.surface.input = draft;
            self.surface.autocomplete_selected = 0;
            self.surface.autocomplete_dismissed = None;
            self.restore_rejected_submissions();
        }
    }

    /// Ask the daemon to add `message` to the next request of the running
    /// direct child `child_id`. Returns whether the request went out.
    pub(crate) async fn send_child_steer(&mut self, child_id: &str, message: &str) -> Result<bool> {
        let Some(parent_id) = self.snapshot.session_id.clone() else {
            self.warning("Steering needs the attached parent session.");
            return Ok(false);
        };
        if !self.link_connected() {
            self.failure("offline: the steer was not sent");
            return Ok(false);
        }
        self.client
            .send(ClientRequest::ChildSteer {
                parent_id,
                child_id: child_id.to_string(),
                message: message.to_string(),
                action_id: uuid::Uuid::new_v4().to_string(),
            })
            .await?;
        Ok(true)
    }

    /// Ask the daemon to resume the finished child `child_id` of the
    /// attached session in the background: another turn in its own session,
    /// with its history. Returns whether the request went out.
    pub(crate) async fn send_child_resume(
        &mut self,
        child_id: &str,
        message: &str,
    ) -> Result<bool> {
        let Some(parent_session_id) = self.snapshot.session_id.clone() else {
            self.warning("Resuming a child needs the attached parent session.");
            return Ok(false);
        };
        if !self.link_connected() {
            self.failure("offline: the resume was not sent");
            return Ok(false);
        }
        self.client
            .send(ClientRequest::ResumeChild {
                parent_session_id,
                child_session_id: child_id.to_string(),
                message: message.to_string(),
                action_id: uuid::Uuid::new_v4().to_string(),
            })
            .await?;
        Ok(true)
    }

    /// Ask the daemon to apply the isolated child `child_id`'s changes to
    /// the attached session's workspace, or with `discard` to remove the
    /// child's copy without applying. Returns whether the request went out;
    /// what it did arrives as `ChildChangesApplied`.
    pub(crate) async fn send_child_apply(
        &mut self,
        child_id: &str,
        paths: Option<Vec<String>>,
        discard: bool,
    ) -> Result<bool> {
        let Some(session_id) = self.snapshot.session_id.clone() else {
            self.warning("Applying a child's changes needs the attached parent session.");
            return Ok(false);
        };
        if !self.link_connected() {
            self.failure("offline: the apply was not sent");
            return Ok(false);
        }
        self.client
            .send(ClientRequest::ApplyChildChanges {
                session_id,
                spawn_id: child_id.to_string(),
                action_id: uuid::Uuid::new_v4().to_string(),
                paths,
                discard,
            })
            .await?;
        Ok(true)
    }

    /// Ask the daemon for the changed files of the isolated child
    /// `child_id`. Returns whether the request went out; the answer arrives
    /// as `ChildChangesListed`.
    pub(crate) async fn send_child_changes(&mut self, child_id: &str) -> Result<bool> {
        let Some(session_id) = self.snapshot.session_id.clone() else {
            return Ok(false);
        };
        if !self.link_connected() {
            return Ok(false);
        }
        self.client
            .send(ClientRequest::ListChildChanges {
                session_id,
                spawn_id: child_id.to_string(),
            })
            .await?;
        Ok(true)
    }

    pub(crate) async fn dispatch_action(&mut self, action: UiAction) -> Result<LoopControl> {
        // Esc in a child's input returns to main, in every mode that binds it
        // to `input.interrupt_queue` (insert, normal and approval by
        // default). It never interrupts a turn there: Ctrl-C interrupts the
        // child's (`handle_cancel_or_exit`).
        if self.snapshot.observation.is_some() && matches!(action, UiAction::InterruptForQueue) {
            self.leave_child_observation().await?;
            return Ok(LoopControl::Continue);
        }
        match action {
            UiAction::AgentBack => {
                if self.snapshot.observation.is_some() {
                    self.go_up_a_level().await?;
                } else {
                    self.notice("no agent view to return from");
                }
                Ok(LoopControl::Continue)
            }
            UiAction::Noop => Ok(LoopControl::Continue),

            UiAction::Quit => Ok(LoopControl::Exit),

            UiAction::CancelOrExit => self.handle_cancel_or_exit().await,
            UiAction::ClearOrCancel => {
                if !self.surface.input.text.is_empty() {
                    return self.handle_input_action(InputAction::Clear).await;
                }
                self.handle_cancel_or_exit().await
            }
            UiAction::Suspend => {
                self.request_editor(editor::EditorJob::Suspend);
                Ok(LoopControl::Continue)
            }
            UiAction::InterruptForQueue => {
                if self.is_agent_running() || !self.snapshot.queue.is_empty() {
                    self.interrupt_for_queue().await
                } else if self.surface.mode == "insert" {
                    Box::pin(self.dispatch_action(UiAction::EnterNormalMode)).await
                } else if self.surface.mode == "normal" {
                    Box::pin(self.dispatch_action(UiAction::ReturnToInsert)).await
                } else {
                    Ok(LoopControl::Continue)
                }
            }

            UiAction::CommandPalette => self.run_registered_action("palette.open").await,

            UiAction::AutocompleteNext => {
                self.ac_select(1);
                Ok(LoopControl::Continue)
            }
            UiAction::AutocompletePrev => {
                self.ac_select(-1);
                Ok(LoopControl::Continue)
            }
            UiAction::AutocompleteAccept { submit } => {
                // Boxed: accept runs the line, whose own action would make
                // this arm recurse.
                let items = self.compute_autocomplete_items();
                Box::pin(self.accept_autocomplete(&items, submit)).await
            }
            UiAction::AutocompleteClose => {
                self.surface.autocomplete_selected = 0;
                self.surface.autocomplete_dismissed = Some(self.surface.input.text.clone());
                Ok(LoopControl::Continue)
            }

            UiAction::RefreshProviderUsage => {
                if let Some(session_id) = &self.snapshot.session_id {
                    let request_id = uuid::Uuid::new_v4().to_string();
                    self.client
                        .send(ClientRequest::ListProviderUsage {
                            session_id: session_id.clone(),
                            request_id: request_id.clone(),
                        })
                        .await?;
                    self.snapshot.begin_provider_usage(request_id);
                }
                Ok(LoopControl::Continue)
            }

            UiAction::SetMode { mode } => {
                self.surface.mode = mode;
                Ok(LoopControl::Continue)
            }

            UiAction::FocusPanel { panel } => {
                self.surface.focus = Some(panel);
                Ok(LoopControl::Continue)
            }

            UiAction::FocusNext => {
                // Advance to the next focusable panel.
                let panel_ids: Vec<String> = {
                    let panels = self.lua.registries.panels.lock().unwrap();
                    panels
                        .enabled_panels()
                        .iter()
                        .filter(|p| p.focusable)
                        .map(|p| p.id.clone())
                        .collect()
                };
                if !panel_ids.is_empty() {
                    let current_idx = self
                        .surface
                        .focus
                        .as_ref()
                        .and_then(|f| panel_ids.iter().position(|id| id == f))
                        .unwrap_or(0);
                    let next_idx = (current_idx + 1) % panel_ids.len();
                    self.surface.focus = Some(panel_ids[next_idx].clone());
                }
                Ok(LoopControl::Continue)
            }

            UiAction::FocusPrevious => {
                let panel_ids: Vec<String> = {
                    let panels = self.lua.registries.panels.lock().unwrap();
                    panels
                        .enabled_panels()
                        .iter()
                        .filter(|p| p.focusable)
                        .map(|p| p.id.clone())
                        .collect()
                };
                if !panel_ids.is_empty() {
                    let current_idx = self
                        .surface
                        .focus
                        .as_ref()
                        .and_then(|f| panel_ids.iter().position(|id| id == f))
                        .unwrap_or(0);
                    let prev_idx = if current_idx == 0 {
                        panel_ids.len() - 1
                    } else {
                        current_idx - 1
                    };
                    self.surface.focus = Some(panel_ids[prev_idx].clone());
                }
                Ok(LoopControl::Continue)
            }

            UiAction::Scroll { panel, rows } => {
                let offset = self.surface.scroll_offsets.entry(panel).or_insert(0);
                if rows == i16::MIN {
                    *offset = 0;
                } else if rows == i16::MAX {
                    *offset = u16::MAX;
                } else if rows > 0 {
                    *offset = offset.saturating_add(rows as u16);
                } else {
                    *offset = offset.saturating_sub((-rows) as u16);
                }
                Ok(LoopControl::Continue)
            }

            UiAction::Page { panel, pages } => {
                let step: u16 = 10; // approximate page size
                let offset = self.surface.scroll_offsets.entry(panel).or_insert(0);
                if pages > 0 {
                    *offset = offset.saturating_add((pages as u16) * step);
                } else {
                    *offset = offset.saturating_sub(((-pages) as u16) * step);
                }
                Ok(LoopControl::Continue)
            }

            UiAction::TogglePanel { panel } => {
                // A name matching a declared panel group toggles every member
                // together; otherwise it toggles the single panel with that
                // id. Group membership comes from the Lua panel specs
                // (`group = "sidebar"`), so user-registered panels join a
                // group without Rust changes.
                let members = {
                    let panels = self.lua.registries.panels.lock().unwrap();
                    panels.group_members(&panel)
                };
                if !members.is_empty() {
                    let all_hidden = members
                        .iter()
                        .all(|p| self.surface.hidden_panels.contains(p));
                    if all_hidden {
                        for p in &members {
                            self.surface.hidden_panels.remove(p);
                        }
                    } else {
                        for p in &members {
                            self.surface.hidden_panels.insert(p.clone());
                        }
                    }
                } else if self.lua.registries.panels.lock().unwrap().contains(&panel) {
                    // Any panel in the registry — built-in or Lua-registered —
                    // can be toggled, not just a hardcoded set.
                    if self.surface.hidden_panels.contains(&panel) {
                        self.surface.hidden_panels.remove(&panel);
                    } else {
                        self.surface.hidden_panels.insert(panel);
                    }
                } else {
                    self.diagnostics.push(UiDiagnostic {
                        kind: UiDiagnosticKind::MissingReference,
                        severity: UiDiagnosticSeverity::Warning,
                        message: format!("cannot toggle unknown panel '{panel}'"),
                        source: None,
                        registry_id: None,
                    });
                }
                Ok(LoopControl::Continue)
            }

            UiAction::EnterNormalMode => {
                // If the agent is mid-turn, Esc must cancel the in-flight
                // turn rather than enter normal mode. The early
                // Esc-while-running check in `handle_key` covers the common
                // path, but there is a timing window where `is_agent_running`
                // briefly returns false (e.g. between the last streaming
                // delta and the TurnReady event) and Esc falls through to
                // keymap resolution. Guard here too so the user is never
                // trapped in a normal/insert toggle loop instead of
                // cancelling.
                if self.is_agent_running() {
                    return self.handle_cancel_or_exit().await;
                }

                // Esc ladder: a non-approval modal still closes first.
                if let Some(top) = self.surface.modal_stack.last()
                    && top != "approval"
                {
                    self.surface.modal_stack.pop();
                    return Ok(LoopControl::Continue);
                }
                self.surface.mode = "normal".to_string();
                self.surface.focus = Some("transcript".to_string());
                if self.surface.transcript_cursor.is_none() {
                    self.surface.transcript_cursor = self
                        .transcript_item_map()
                        .iter()
                        .rev()
                        .find_map(|e| item_field_str(e, "item_id"));
                }
                Ok(LoopControl::Continue)
            }

            UiAction::ReturnToInsert => {
                if self.surface.search_query.is_some() {
                    self.clear_search();
                }
                self.surface.mode = "insert".to_string();
                self.surface.focus = None;
                Ok(LoopControl::Continue)
            }

            UiAction::ToggleThinking => {
                self.toggle_thinking();
                Ok(LoopControl::Continue)
            }

            UiAction::TranscriptCursor { delta } => {
                // Two passes over the borrowed map, no per-entry allocation:
                // find the cursor among the entries that have an id, then
                // take the id at the target position.
                let items = self.transcript_item_map();
                let ids = || {
                    items
                        .iter()
                        .filter_map(|e| e.get("item_id").and_then(|v| v.as_str()))
                };
                let count = ids().count();
                if count > 0 {
                    let cur = self.surface.transcript_cursor.as_deref();
                    let new_idx = match cur.and_then(|c| ids().position(|id| id == c)) {
                        Some(i) => (i as i32 + delta).clamp(0, count as i32 - 1) as usize,
                        None if delta >= 0 => 0,
                        None => count - 1,
                    };
                    self.surface.transcript_cursor = ids().nth(new_idx).map(str::to_string);
                    self.ensure_cursor_visible();
                }
                Ok(LoopControl::Continue)
            }

            UiAction::TranscriptCursorTo { last } => {
                let items = self.transcript_item_map();
                let pick = if last {
                    items
                        .iter()
                        .rev()
                        .find_map(|e| item_field_str(e, "item_id"))
                } else {
                    items.iter().find_map(|e| item_field_str(e, "item_id"))
                };
                if pick.is_some() {
                    self.surface.transcript_cursor = pick;
                    self.ensure_cursor_visible();
                }
                Ok(LoopControl::Continue)
            }

            UiAction::ToggleFold => {
                let cur = self.surface.transcript_cursor.as_deref();
                let flip = self
                    .transcript_item_map()
                    .iter()
                    .find(|e| cur.is_some_and(|cur| item_id_is(e, cur)))
                    .filter(|entry| entry.get("foldable").and_then(|v| v.as_bool()) == Some(true))
                    .and_then(|entry| {
                        // The renderer publishes the current effective state
                        // in `open`, so we flip that without re-deriving
                        // per-type defaults here.
                        let open = entry.get("open").and_then(|v| v.as_bool()).unwrap_or(false);
                        item_field_str(entry, "fold_id").map(|fid| (fid, !open))
                    });
                if let Some((fid, open)) = flip {
                    self.set_transcript_fold(fid, open);
                }
                Ok(LoopControl::Continue)
            }

            UiAction::SetAllFolds { open } => {
                let foldable: Vec<String> = self
                    .transcript_item_map()
                    .iter()
                    .filter(|e| e.get("foldable").and_then(|v| v.as_bool()) == Some(true))
                    .filter_map(|e| item_field_str(e, "fold_id"))
                    .collect();
                for fid in foldable {
                    self.set_transcript_fold(fid, open);
                }
                Ok(LoopControl::Continue)
            }

            UiAction::Input(input_action) => self.handle_input_action(input_action).await,

            UiAction::ApprovalRespond { approved } => {
                // A card with choices has no plain yes: `y` takes the first.
                if approved && self.card_has_choices() {
                    return self
                        .answer_batch(Answer::Choice {
                            index: 0,
                            feedback: None,
                        })
                        .await;
                }
                self.answer_batch(Answer::Plain {
                    approved,
                    scope: rb_ipc::ApprovalScope::Once,
                })
                .await
            }

            // An answer for the session or the project means nothing for a
            // card whose options already say what happens next, or one that
            // does not offer it.
            UiAction::ApprovalRespondSession | UiAction::ApprovalRespondProject
                if self.card_has_choices() =>
            {
                Ok(LoopControl::Continue)
            }
            UiAction::ApprovalRespondSession
                if !self.scope_offered(rb_ipc::ApprovalScope::Session) =>
            {
                Ok(LoopControl::Continue)
            }
            UiAction::ApprovalRespondProject
                if !self.scope_offered(rb_ipc::ApprovalScope::Project) =>
            {
                Ok(LoopControl::Continue)
            }

            UiAction::ApprovalRespondSession => {
                self.answer_batch(Answer::Plain {
                    approved: true,
                    scope: rb_ipc::ApprovalScope::Session,
                })
                .await
            }

            UiAction::ApprovalRespondProject => {
                self.answer_batch(Answer::Plain {
                    approved: true,
                    scope: rb_ipc::ApprovalScope::Project,
                })
                .await
            }

            // The always line: the standing grant it shows, at the breadth
            // and scope `tab` left it on. Nothing to apply when the call
            // offers no standing answer, or the card speaks in options.
            UiAction::ApprovalRespondAlways
                if self.card_has_choices()
                    || !self.scope_offered(self.surface.approval_grant.scope) =>
            {
                Ok(LoopControl::Continue)
            }
            UiAction::ApprovalRespondAlways => {
                let choice = self.surface.approval_grant;
                // The breadth of the standing answer the always line shows,
                // at the stop `tab` left it on: the same build the line, the
                // approval vm and `rb.ui.approval.answer` share.
                let breadth =
                    self.snapshot.approval.batch.first().and_then(|item| {
                        super::approval_card::standing_answer(item, &choice).breadth
                    });
                self.answer_batch(Answer::Always {
                    scope: choice.scope,
                    breadth,
                })
                .await
            }

            // `tab`: breadth first (when the call offers a pattern grant),
            // then scope, then around.
            UiAction::ApprovalCycleGrant => {
                self.cycle_approval_grant();
                Ok(LoopControl::Continue)
            }

            UiAction::ApprovalChoose { index } => self.choose_on_card(index).await,

            UiAction::SearchCancel => {
                self.search_cancel();
                Ok(LoopControl::Continue)
            }
            UiAction::SearchCommit => {
                self.search_commit();
                Ok(LoopControl::Continue)
            }
            UiAction::SearchToggleThinking => {
                if self.surface.mode == "search" {
                    self.toggle_search_thinking();
                }
                Ok(LoopControl::Continue)
            }
            UiAction::SearchDeleteChar => {
                self.search_delete_char();
                Ok(LoopControl::Continue)
            }
            UiAction::CodeBlockMove { delta } => {
                self.move_code_block(delta);
                Ok(LoopControl::Continue)
            }
            UiAction::CodeBlockCopyHighlighted => {
                self.copy_highlighted_code_block();
                Ok(LoopControl::Continue)
            }
            UiAction::CodeBlockCancel => {
                self.cancel_code_block_mode();
                Ok(LoopControl::Continue)
            }

            UiAction::ApprovalEdit => {
                let editable = self
                    .snapshot
                    .approval
                    .batch
                    .first()
                    .is_some_and(|item| item.editable.is_some());
                if editable {
                    self.request_editor(editor::EditorJob::ApprovalInput);
                } else {
                    self.snapshot.daemon.status = "nothing on this card can be edited".to_string();
                }
                Ok(LoopControl::Continue)
            }

            // `c`: words that approve once and reach the model after the
            // result. A call an MCP client made has no turn to read them.
            UiAction::ApprovalComment => {
                if self.surface.mode == "approval"
                    && self
                        .snapshot
                        .approval
                        .batch
                        .first()
                        .is_some_and(|item| !item.served)
                    && !self.card_has_choices()
                {
                    self.surface.approval_feedback = Some(String::new());
                    self.surface.approval_text = crate::state::ApprovalText::Comment;
                }
                Ok(LoopControl::Continue)
            }

            UiAction::EditInput => {
                self.request_editor(editor::EditorJob::Input);
                Ok(LoopControl::Continue)
            }

            UiAction::PasteImage => {
                self.paste_image_action().await?;
                Ok(LoopControl::Continue)
            }

            UiAction::ApprovalToggleDetails => {
                if self.surface.mode == "approval" {
                    self.surface.approval_expanded = !self.surface.approval_expanded;
                }
                Ok(LoopControl::Continue)
            }

            // `?`: the rows a reviewer wants and the card's one-line body
            // leaves out (rule ids, the call id, the matched rules).
            UiAction::ApprovalDetails => {
                if self.surface.mode == "approval" {
                    self.surface.approval_details = !self.surface.approval_details;
                }
                Ok(LoopControl::Continue)
            }

            // `t`: type the reason a denial sends the model as the call's
            // result.
            UiAction::ApprovalDenyWithReason => {
                if self.surface.mode == "approval" && !self.card_has_choices() {
                    self.surface.approval_feedback = Some(String::new());
                    self.surface.approval_text = crate::state::ApprovalText::Deny;
                }
                Ok(LoopControl::Continue)
            }

            UiAction::Ipc { request } => {
                self.client.send(request).await?;
                Ok(LoopControl::Continue)
            }

            UiAction::Sequence { actions } => {
                for a in actions {
                    match Box::pin(self.dispatch_action(a)).await? {
                        LoopControl::Exit => return Ok(LoopControl::Exit),
                        LoopControl::Continue => {}
                    }
                }
                Ok(LoopControl::Continue)
            }

            UiAction::LuaCallback { callback_id } => {
                let ctx = serde_json::json!({
                    "session_id": self.snapshot.session_id,
                    "state": serde_json::to_value(&self.snapshot).unwrap_or_default(),
                });
                self.before_lua();
                match self.lua.call_command(&callback_id, ctx) {
                    Ok(result) => {
                        let (ctrl, deferred) = self.apply_command_result(result).await?;
                        if let Some(action) = deferred {
                            return Box::pin(self.dispatch_action(action)).await;
                        }
                        Ok(ctrl)
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, callback_id = %callback_id, "lua callback error");
                        Ok(LoopControl::Continue)
                    }
                }
            }

            UiAction::Command { line } => {
                // A command that returns `/itself`, or two that return each
                // other, would never end.
                if self.lua_ui.command_depth >= 8 {
                    self.failure(format!(
                        "{line} was not run: commands started one another more than 8 deep"
                    ));
                    return Ok(LoopControl::Continue);
                }
                self.lua_ui.command_depth += 1;
                let result = self.run_or_defer(line).await;
                self.lua_ui.command_depth -= 1;
                result
            }

            UiAction::ShowHelp => self.run_registered_action("help.open").await,

            UiAction::OpenSessionPicker => {
                // The session picker is the `picker.session` surface's
                // built-in, drawn by the UI's Lua. It opens through the same
                // path as every other picker: the context it reads (the
                // session on screen and its working directory) is refreshed
                // first, so a key opens it on what the view holds now.
                self.before_lua();
                self.lua.open_builtin_picker("session")?;
                Ok(LoopControl::Continue)
            }

            UiAction::OpenNewSession => {
                self.open_new_session().await?;
                Ok(LoopControl::Continue)
            }

            UiAction::CopyLastAssistantMessage => {
                self.do_copy_last_assistant_message();
                Ok(LoopControl::Continue)
            }

            UiAction::CopyCodeBlock { index } => {
                self.do_copy_code_block(index);
                Ok(LoopControl::Continue)
            }

            UiAction::EnterCodeBlockMode => {
                self.do_enter_code_block_mode();
                Ok(LoopControl::Continue)
            }

            UiAction::EnterSearchMode | UiAction::EnterReverseSearchMode => {
                self.enter_search(matches!(action, UiAction::EnterReverseSearchMode));
                Ok(LoopControl::Continue)
            }

            UiAction::SearchNext | UiAction::SearchPrev => {
                // During query entry the arrows and Ctrl-R/F have fixed directions.
                // After Enter, n repeats the search and N goes the other way.
                let reverse = self.surface.search_nav.reverse && self.surface.mode != "search";
                let older = matches!(action, UiAction::SearchPrev) ^ reverse;
                self.goto_search_match(if older { -1 } else { 1 });
                Ok(LoopControl::Continue)
            }
            UiAction::ToggleDictation => self.handle_dictation_toggle().await,
            UiAction::CancelDictation => {
                self.cancel_dictation().await;
                Ok(LoopControl::Continue)
            }

            UiAction::SetMouseCapture { enabled } => {
                // Only the option changes here. The event loop applies it to
                // the terminal before the next frame, the same way it applies
                // what `init.lua` asked for.
                let on = {
                    let mut options = self
                        .lua
                        .registries
                        .options
                        .lock()
                        .map_err(|e| anyhow!("{e}"))?;
                    options.mouse = enabled.unwrap_or(!options.mouse);
                    options.mouse
                };
                let message = if on {
                    "mouse capture on: the wheel scrolls the transcript, hold Shift to select text"
                } else {
                    "mouse capture off: the terminal selects text, PageUp and PageDown scroll the transcript"
                };
                self.confirmation(message);
                Ok(LoopControl::Continue)
            }
        }
    }

    /// Whether every call on the card offers a standing answer of `scope`
    /// (`grants.standing_scopes`): not one a rule of the config or a
    /// checkpoint asked, and no project answer in a session without a
    /// project. A call that came with no grants offers both.
    pub(crate) fn scope_offered(&self, scope: rb_ipc::ApprovalScope) -> bool {
        self.snapshot.approval.batch.iter().all(|item| {
            item.grants
                .as_ref()
                .is_none_or(|grants| grants.standing_scopes.contains(&scope))
        })
    }

    fn card_has_choices(&self) -> bool {
        self.snapshot
            .approval
            .batch
            .first()
            .is_some_and(|item| !item.choices.is_empty())
    }

    /// Answer the card with its `index`th option. The option that sends the
    /// plan back for more planning first asks for the feedback.
    async fn choose_on_card(&mut self, index: usize) -> Result<LoopControl> {
        let Some(item) = self.snapshot.approval.batch.first() else {
            return Ok(LoopControl::Continue);
        };
        let Some(option) = item.choices.get(index) else {
            return Ok(LoopControl::Continue);
        };
        if option.choice == rb_ipc::ApprovalChoice::PlanKeep {
            self.surface.approval_feedback = Some(String::new());
            self.surface.approval_text = crate::state::ApprovalText::Plan;
            return Ok(LoopControl::Continue);
        }
        self.answer_batch(Answer::Choice {
            index,
            feedback: None,
        })
        .await
    }

    /// Keys while words on the card are typed: a comment that approves once,
    /// the feedback a plan asked for, or the reason a denial sends the model.
    /// Enter sends them, Esc returns to the card, Ctrl-G edits them.
    pub(crate) async fn handle_feedback_key(&mut self, key: KeyEvent) -> Result<LoopControl> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.clear_card_text(),
            KeyCode::Char('c') if control => self.clear_card_text(),
            KeyCode::Char('g') if control => {
                self.request_editor(editor::EditorJob::ApprovalFeedback)
            }
            KeyCode::Char('u') if control => self.surface.approval_feedback = Some(String::new()),
            KeyCode::Enter => {
                let text = self
                    .surface
                    .approval_feedback
                    .take()
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                return match self.surface.approval_text {
                    crate::state::ApprovalText::Comment => {
                        // Nothing typed is a plain approval.
                        self.answer_batch(if text.is_empty() {
                            Answer::Plain {
                                approved: true,
                                scope: rb_ipc::ApprovalScope::Once,
                            }
                        } else {
                            Answer::Comment { comment: text }
                        })
                        .await
                    }
                    crate::state::ApprovalText::Plan => {
                        let keep = self
                            .snapshot
                            .approval
                            .batch
                            .first()
                            .and_then(|item| {
                                item.choices.iter().position(|option| {
                                    option.choice == rb_ipc::ApprovalChoice::PlanKeep
                                })
                            })
                            .unwrap_or(0);
                        self.answer_batch(Answer::Choice {
                            index: keep,
                            feedback: Some(text),
                        })
                        .await
                    }
                    crate::state::ApprovalText::Deny => {
                        self.answer_batch(Answer::Deny { reason: text }).await
                    }
                };
            }
            KeyCode::Backspace => {
                if let Some(text) = self.surface.approval_feedback.as_mut() {
                    text.pop();
                }
            }
            KeyCode::Char(c) if !control => {
                if let Some(text) = self.surface.approval_feedback.as_mut() {
                    text.push(typed_char(c, key.modifiers));
                }
            }
            _ => {}
        }
        Ok(LoopControl::Continue)
    }

    /// Leave the words typed on the card without sending them.
    pub(super) fn clear_card_text(&mut self) {
        self.surface.approval_feedback = None;
        self.surface.approval_text = crate::state::ApprovalText::Comment;
    }

    /// Stage one parent card until the whole atomic batch is answered. Served
    /// cards are independent and go straight to the daemon.
    async fn answer_batch(&mut self, answer: Answer) -> Result<LoopControl> {
        use rb_ipc::{ApprovalChoice, ApprovalDecision, ApprovalScope};

        // The card on screen must be the card being answered, and it must
        // have drawn reviewably: the draw names the approval id of a card
        // that fit, and a card that never drew (a hidden pane, a tiny
        // terminal) cannot be answered with anything but a denial.
        let reviewable = self
            .surface
            .approval_reviewable
            .as_deref()
            .is_some_and(|id| {
                self.snapshot
                    .approval
                    .batch
                    .first()
                    .is_some_and(|item| item.approval_id == id)
            });
        if !reviewable
            && !matches!(
                answer,
                Answer::Plain {
                    approved: false,
                    ..
                } | Answer::Deny { .. }
            )
        {
            return Ok(LoopControl::Continue);
        }

        let Some(item) = self.snapshot.approval.batch.first() else {
            return Ok(LoopControl::Continue);
        };
        let id = item.approval_id.clone();
        let served = item.served;
        let edited = item.edited.then(|| item.args.clone());
        let decision = match answer {
            Answer::Comment { comment } => ApprovalDecision {
                approved: true,
                scope: ApprovalScope::Once,
                reason: Some(comment),
                choice: None,
                input: edited,
                grant: None,
                continue_turn: false,
            },
            Answer::Plain { approved, scope } => ApprovalDecision {
                approved,
                scope: if approved { scope } else { ApprovalScope::Once },
                reason: None,
                choice: None,
                input: edited.filter(|_| approved),
                grant: None,
                continue_turn: false,
            },
            // The denial with a reason: the words are what the model reads
            // as the call's result, and the turn goes on with them. Without
            // any it is a plain denial that ends the turn.
            Answer::Deny { reason } => ApprovalDecision {
                approved: false,
                scope: ApprovalScope::Once,
                continue_turn: !reason.is_empty(),
                reason: (!reason.is_empty()).then_some(reason),
                choice: None,
                input: None,
                grant: None,
            },
            // The standing answer of the always line: the scope `tab` left
            // it on and the breadth the grant offers (`None` lets the
            // daemon apply the grant the card offered).
            Answer::Always { scope, breadth } => ApprovalDecision {
                approved: true,
                scope,
                reason: None,
                choice: None,
                input: edited,
                grant: breadth,
                continue_turn: false,
            },
            Answer::Choice { index, feedback } => {
                let choice = item
                    .choices
                    .get(index)
                    .or(item.choices.first())
                    .map(|o| o.choice);
                ApprovalDecision {
                    approved: true,
                    scope: ApprovalScope::Once,
                    reason: feedback.filter(|_| choice == Some(ApprovalChoice::PlanKeep)),
                    choice,
                    input: edited,
                    grant: None,
                    continue_turn: false,
                }
            }
        };
        self.deliver_approval(&id, decision, served).await
    }

    /// `rb.ui.approval.answer`: the front card, answered from Lua. Unlike
    /// the card's own keys this waits no quiet period and needs no card
    /// drawn reviewably — a Lua card that draws its own carries that
    /// responsibility — but only the front card can be answered: a stale id
    /// is dropped. The decision is built here again, against the card that
    /// is live by now: an edit that landed since the call is part of what
    /// was sent, and a card that changed under the answer (its grants
    /// cleared, its choices replaced) is refused and reported rather than
    /// answered with what the caller never saw.
    pub(crate) async fn answer_approval_from_code(
        &mut self,
        id: &str,
        answer: crate::lua::AnswerSpec,
    ) -> Result<LoopControl> {
        let Some(inputs) = self.current_approval_inputs() else {
            return Ok(LoopControl::Continue);
        };
        let Some(item) = inputs.item.as_ref() else {
            return Ok(LoopControl::Continue);
        };
        if item.approval_id != id {
            return Ok(LoopControl::Continue);
        }
        let served = item.served;
        let decision = crate::lua::build_decision(&inputs, id, &answer).map_err(|message| {
            anyhow!("the approval card changed before the answer was sent: {message}")
        })?;
        self.deliver_approval(id, decision, served).await
    }

    /// Send one card's decision: stage it while the batch's parent cards
    /// wait, hand a served card straight to the daemon, take the card down
    /// and re-arm what the next card needs.
    async fn deliver_approval(
        &mut self,
        id: &str,
        decision: rb_ipc::ApprovalDecision,
        served: bool,
    ) -> Result<LoopControl> {
        use rb_ipc::ApprovalChoice;

        let session_id = self
            .snapshot
            .session_id
            .clone()
            .ok_or_else(|| anyhow!("missing session id"))?;

        if !served && self.surface.parent_approval_ids.is_empty() {
            self.surface.parent_approval_ids = self
                .snapshot
                .approval
                .batch
                .iter()
                .filter(|item| !item.served)
                .map(|item| item.approval_id.clone())
                .collect();
        }
        let mut decisions = std::collections::HashMap::new();
        if served {
            decisions.insert(id.to_string(), decision);
        } else {
            self.surface
                .staged_approvals
                .insert(id.to_string(), decision);
            if self.surface.staged_approvals.len() == self.surface.parent_approval_ids.len() {
                decisions = self.surface.staged_approvals.clone();
            }
        }
        if !decisions.is_empty() {
            self.client
                .send(ClientRequest::BatchApprovalResponse {
                    session_id: session_id.clone(),
                    decisions: decisions.clone(),
                })
                .await?;
            if decisions
                .values()
                .any(|d| d.choice == Some(ApprovalChoice::PlanFresh))
            {
                self.surface.turns.awaiting_plan_handoff = Some(session_id);
            }
            if !served {
                self.surface.staged_approvals.clear();
                self.surface.parent_approval_ids.clear();
            }
        }
        self.snapshot
            .approval
            .batch
            .retain(|item| item.approval_id != id);
        self.surface.approval_expanded = false;
        self.surface.approval_details = false;
        self.surface.approval_fallback = false;
        self.surface.approval_grant = crate::state::ApprovalGrantChoice::default();
        self.surface.approval_reviewable = None;
        self.surface.approval_rect = ratatui::layout::Rect::default();
        self.clear_card_text();
        self.surface.scroll_offsets.remove("input");
        if !self.snapshot.approval.batch.is_empty() {
            self.surface.approval_quiet =
                crate::state::KeyQuiet::with_gap(Instant::now(), self.timing().approval_quiet);
        }
        if self.surface.mode == "approval" && self.snapshot.approval.batch.is_empty() {
            self.surface.mode = self
                .surface
                .mode_before_approval
                .take()
                .unwrap_or_else(|| "insert".to_string());
        }
        Ok(LoopControl::Continue)
    }

    /// `tab` on the always line: breadth first (when the call offers a
    /// pattern grant), then scope, then around. The approval vm follows,
    /// because the mirror reads the same choice.
    pub(super) fn cycle_approval_grant(&mut self) {
        if self.snapshot.approval.batch.is_empty()
            || self.card_has_choices()
            || (!self.scope_offered(rb_ipc::ApprovalScope::Session)
                && !self.scope_offered(rb_ipc::ApprovalScope::Project))
        {
            return;
        }
        let grant = self
            .snapshot
            .approval
            .batch
            .first()
            .and_then(|item| item.grants.as_ref())
            .and_then(|grants| grants.tool.as_ref());
        let (pattern, words) = match grant {
            Some(rb_schema::approval::ApprovalToolGrant::CommandPrefix { args, .. }) => {
                (true, !args.is_empty())
            }
            _ => (false, false),
        };
        // At most a full turn of the wheel: three breadths by two scopes.
        let mut choice = self.surface.approval_grant;
        for _ in 0..6 {
            let next = choice.cycled(pattern, words);
            if next == choice || self.scope_offered(next.scope) {
                choice = next;
                break;
            }
            choice = next;
        }
        self.surface.approval_grant = choice;
    }

    /// The keys of the fallback card, drawn when a later Lua card fails:
    /// `y` approves once, `n` and Esc deny. Every other key is swallowed,
    /// so the card is answered rather than walked past. The card still
    /// gates itself: `y` needs the fallback to have drawn reviewably.
    pub(crate) async fn approval_fallback_key(&mut self, key: KeyEvent) -> Result<LoopControl> {
        if key.kind == KeyEventKind::Press && key.modifiers.is_empty() {
            match key.code {
                KeyCode::Char('y') => {
                    return self
                        .answer_batch(Answer::Plain {
                            approved: true,
                            scope: rb_ipc::ApprovalScope::Once,
                        })
                        .await;
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    return self
                        .answer_batch(Answer::Deny {
                            reason: String::new(),
                        })
                        .await;
                }
                _ => {}
            }
        }
        Ok(LoopControl::Continue)
    }

    pub(crate) async fn execute_command(
        &mut self,
        input: &str,
        session_id: String,
    ) -> Result<LoopControl> {
        // Parse via command registry first.
        let parse_result = {
            let cmds = self.lua.registries.commands.lock().unwrap();
            parse_slash(input, &cmds)
        };

        match parse_result {
            Ok((name, args)) => {
                // A command that acts on the attached session would act on
                // the main session from a child's view, not on the child the
                // screen shows: it is refused there. Daemon commands are all
                // such (they may start a turn); the UI's say `session = true`.
                if self.snapshot.observation.is_some()
                    && self
                        .lua
                        .registries
                        .commands
                        .lock()
                        .unwrap()
                        .get(&name)
                        .is_some_and(|spec| spec.session)
                {
                    self.warning(format!(
                        "/{name} acts on the main session, not this agent. Esc returns to it."
                    ));
                    return Ok(LoopControl::Continue);
                }

                // The owner-only commands run here, in Rust, and only for
                // the line the owner typed: no Lua, a plugin's included,
                // can grant self-dev rights or stop a swap.
                if let Some(control) = self.owner_command(&name, &args, input, &session_id).await? {
                    return Ok(control);
                }

                // Daemon commands (skills, MCP prompts, plugin commands,
                // `compact`) carry no Lua callback: the roster registered
                // them (source = "skill" or "daemon"). They run in the
                // daemon, so a headless client runs them too. What a command
                // says comes back as a notice, and a prompt it sends is
                // echoed by the daemon's MessageAdded (a SkillInvocation
                // block), so nothing is echoed locally, or the transcript
                // would show it twice.
                // A line that cannot run as typed never reaches the model or
                // the daemon: extra words on a command that takes none, or
                // a required argument left out.
                if self.reject_command_line(&name, &args, input).await? {
                    return Ok(LoopControl::Continue);
                }

                let daemon_source = {
                    let cmds = self.lua.registries.commands.lock().unwrap();
                    cmds.get(&name)
                        .map(|s| s.source.clone())
                        .filter(|source| source == "skill" || source == "daemon")
                };
                if let Some(source) = daemon_source {
                    // Preserve the raw argument text (internal spacing and
                    // all) rather than the whitespace-split `args`: a prompt
                    // may care about exact phrasing. Strip the leading
                    // `/<token>` off the original input.
                    let args_str = input
                        .strip_prefix('/')
                        .unwrap_or(input)
                        .split_once(char::is_whitespace)
                        .map(|(_, rest)| rest.trim().to_string())
                        .unwrap_or_default();
                    // The command holds the session's turn slot until it
                    // ends, whether it starts a turn or runs a Lua function
                    // that waits. Flip the waiting flags before the send so
                    // the first redraw shows the spinner and Esc sends
                    // `CancelTurn`, as the normal-message path does.
                    // `CommandDone` or an `Error` ends it.
                    self.surface.waiting_since = Some(Instant::now());
                    self.snapshot.transcript.streaming.waiting = true;
                    self.snapshot.daemon.status = if source == "skill" {
                        "streaming".to_string()
                    } else {
                        format!("running /{name}")
                    };
                    self.client
                        .send(ClientRequest::RunCommand {
                            session_id,
                            name: name.clone(),
                            args: args_str,
                            origin: rb_ipc::CommandOrigin::Tui,
                        })
                        .await?;
                    return Ok(LoopControl::Continue);
                }

                // The command leaves nothing of its own in the transcript:
                // what it does shows as its result (a notice, a picker, an
                // overlay), not as a message the user never sent. A line in
                // the transcript is a message to the model.

                // Look up the command's callback id.
                let callback_id_opt: Option<String> = {
                    // The CommandRegistry holds CommandSpec; we need an
                    // action/callback to invoke. For Lua-registered commands the
                    // registry doesn't carry a callback_id directly — that
                    // binding lives in the CallbackTable. We map the command
                    // name to its callback id via the callback table key
                    // convention: "cmd.<name>".
                    let cbs = self.lua.registries.callbacks.lock().unwrap();
                    let candidate = format!("cmd.{}", name);
                    if cbs.contains(&candidate) {
                        Some(candidate)
                    } else {
                        None
                    }
                };

                if let Some(callback_id) = callback_id_opt {
                    let ctx = serde_json::json!({
                        "session_id": session_id,
                        "args": args,
                        "input": input,
                        "state": serde_json::to_value(&self.snapshot).unwrap_or_default(),
                    });
                    self.before_lua();
                    match self.lua.call_command(&callback_id, ctx) {
                        Ok(result) => {
                            let result = result.echoed(input);
                            let (ctrl, deferred) = self.apply_command_result(result).await?;
                            if let Some(action) = deferred {
                                return Box::pin(self.dispatch_action(action)).await;
                            }
                            return Ok(ctrl);
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, command = %name, "command callback error");
                            self.failure(format!("/{name} failed: {e}"));
                            return Ok(LoopControl::Continue);
                        }
                    }
                }

                // The command is registered (parse_slash accepted it) but has
                // neither a Lua run-callback nor a skill source. That means a
                // registration without a `run` body — surface it rather than
                // silently no-op, since every real command should dispatch.
                self.failure(format!("command /{name} is registered but has no action"));
                self.diagnostics.push(UiDiagnostic {
                    kind: UiDiagnosticKind::UnknownCommand,
                    severity: UiDiagnosticSeverity::Warning,
                    message: format!("command /{name} has no run handler"),
                    source: None,
                    registry_id: None,
                });
                Ok(LoopControl::Continue)
            }
            Err(CommandError::UnknownCommand { name }) => {
                self.diagnostics.push(UiDiagnostic {
                    kind: UiDiagnosticKind::UnknownCommand,
                    severity: UiDiagnosticSeverity::Warning,
                    message: format!("unknown command: /{name}"),
                    source: None,
                    registry_id: None,
                });
                self.failure(format!(
                    "unknown command: /{name}\nNothing was sent. Open the command palette with Ctrl-P to choose a command."
                ));
                Ok(LoopControl::Continue)
            }
            Err(e) => {
                tracing::warn!(error = %e, "command parse error");
                self.failure(e.to_string());
                Ok(LoopControl::Continue)
            }
        }
    }

    /// A slash-prefixed sentence can discuss a command without invoking it.
    /// Commands that declare arguments still own their argument parsing.
    pub(crate) fn is_command_input(&self, input: &str) -> bool {
        if !input.starts_with('/') {
            return false;
        }
        let parsed = {
            let cmds = self.lua.registries.commands.lock().unwrap();
            parse_slash(input, &cmds)
        };
        match parsed {
            // A known command is a command, whatever follows its name: a
            // line that cannot run is answered with its usage, never sent
            // to the model.
            Ok(_) => true,
            Err(CommandError::UnknownCommand { .. }) => false,
            Err(_) => true,
        }
    }

    /// Why `/name args` cannot run: the command takes no arguments and some
    /// were typed. Skills and the daemon's commands read the rest of the
    /// line themselves. A command with an argument hint
    /// takes free text.
    pub(crate) fn stray_arguments(&self, name: &str, args: &[String]) -> Option<String> {
        if args.is_empty() {
            return None;
        }
        let cmds = self.lua.registries.commands.lock().unwrap();
        let spec = cmds.get(name)?;
        if !spec.args.is_empty()
            || spec.arg_hint.is_some()
            || spec.source == "skill"
            || spec.source == "daemon"
        {
            return None;
        }
        Some(format!("/{} takes no arguments", spec.name))
    }

    /// Answer a line that cannot run as typed. `true` when it was answered
    /// and nothing may run: the command takes no arguments and got some, or
    /// a required argument is missing. A missing argument that has a
    /// completion source opens the `command.arg_picker` action with the
    /// values; one without gets the usage as an error notice, and the typed line
    /// goes back in an empty input box, so nothing is lost.
    async fn reject_command_line(
        &mut self,
        name: &str,
        args: &[String],
        input: &str,
    ) -> Result<bool> {
        let spec = self
            .lua
            .registries
            .commands
            .lock()
            .unwrap()
            .get(name)
            .cloned();
        let Some(spec) = spec else {
            return Ok(false);
        };
        let problem = if let Some(problem) = self.stray_arguments(name, args) {
            problem
        } else if let Some((index, arg)) = spec.missing_required(args) {
            if let Some(complete) = &arg.complete {
                let values: Vec<serde_json::Value> = self
                    .resolve_arg_candidates(
                        complete,
                        &ArgPosition {
                            command: name,
                            index,
                            query: "",
                        },
                    )
                    .into_iter()
                    .map(|(value, description)| {
                        serde_json::json!({ "value": value, "description": description })
                    })
                    .collect();
                let known = self
                    .lua
                    .registries
                    .actions
                    .lock()
                    .unwrap()
                    .get(ARG_PICKER_ACTION)
                    .is_some();
                if known && !values.is_empty() {
                    let ctx = serde_json::json!({
                        "session_id": self.snapshot.session_id,
                        "command": spec.name,
                        "arg": arg.name,
                        "index": index,
                        "typed": args,
                        "values": values,
                        "state": serde_json::to_value(&self.snapshot).unwrap_or_default(),
                    });
                    self.before_lua();
                    match self.lua.call_command(ARG_PICKER_ACTION, ctx) {
                        Ok(result) => {
                            let (_, deferred) = self.apply_command_result(result).await?;
                            if let Some(action) = deferred {
                                Box::pin(self.dispatch_action(action)).await?;
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, command = %name, "argument picker error");
                            self.failure(format!("/{name} failed: {e}"));
                        }
                    }
                    return Ok(true);
                }
            }
            format!("/{} needs <{}>", spec.name, arg.name)
        } else {
            return Ok(false);
        };
        use rb_schema::transcript::{CommandStatus, ContentBlock};
        self.report(ContentBlock::CommandNotice {
            command: Some(input.to_string()),
            title: Some(problem),
            status: Some(CommandStatus::Err),
            lines: vec![format!("usage: {}", spec.usage())],
            table: Vec::new(),
            sections: Vec::new(),
        });
        if self.surface.input.text.is_empty() {
            self.surface.input.text = input.to_string();
            self.surface.input.cursor = input.len();
        }
        Ok(true)
    }

    /// Run the action a UI component registered under `name`. The palette and
    /// help are components of the runtime's UI: a UI that does not register
    /// them gets a notice, not a panic.
    async fn run_registered_action(&mut self, name: &str) -> Result<LoopControl> {
        let known = self
            .lua
            .registries
            .actions
            .lock()
            .unwrap()
            .get(name)
            .is_some();
        if !known {
            self.failure(format!("this UI has no '{name}' action"));
            return Ok(LoopControl::Continue);
        }
        Box::pin(self.dispatch_action(UiAction::LuaCallback {
            callback_id: name.to_string(),
        }))
        .await
    }

    /// Apply a CommandResult returned from a Lua command callback.
    ///
    /// Returns `(LoopControl, Option<UiAction>)`. When the action is `Some`,
    /// the caller must dispatch it. This avoids async recursion between
    /// `apply_command_result` and `dispatch_action`.
    pub(crate) async fn apply_command_result(
        &mut self,
        result: CommandResult,
    ) -> Result<(LoopControl, Option<UiAction>)> {
        match result {
            CommandResult::Ipc(value) => {
                match serde_json::from_value::<ClientRequest>(value) {
                    Ok(ref req) if owner_only(req) => {
                        self.warning(
                            "only the owner can do that: type /selfdev or /swap cancel in the input box",
                        );
                    }
                    // A command's result names no owner it can be held to.
                    Ok(ref req) if saves_settings(req) => {
                        self.warning("only /settings and /theme save settings");
                    }
                    Ok(ClientRequest::SetPermissionMode { ref session_id, .. })
                        if self.snapshot.session_id.as_ref() != Some(session_id)
                            && !self
                                .snapshot
                                .runs
                                .by_id
                                .get(session_id)
                                .is_some_and(|run| run["status"] == "running") =>
                    {
                        self.warning("Child control expired; select a running child again.");
                    }
                    Ok(mut req) => {
                        self.note_history_request(&req);
                        // Only the explicit command gets a token; autocomplete
                        // uses the same list without opening a picker.
                        let pending_mode = if let ClientRequest::ListPermissionModes {
                            session_id,
                            picker_id,
                        } = &mut req
                        {
                            self.next_mode_picker_id += 1;
                            *picker_id = Some(self.next_mode_picker_id);
                            Some((session_id.clone(), self.next_mode_picker_id))
                        } else {
                            None
                        };
                        let usage_request = match &req {
                            ClientRequest::ListProviderUsage { request_id, .. } => {
                                Some(request_id.clone())
                            }
                            _ => None,
                        };
                        // Mark an explicit `/skills` request so the resulting
                        // CommandList prints the skills to the transcript. The
                        // session-open roster push uses the same event but must
                        // stay silent.
                        if matches!(req, ClientRequest::ListCommands { .. }) {
                            self.skills_list_requested = true;
                        }
                        // A request that cannot go out says so: the command
                        // otherwise looks as if it ran.
                        if let Err(e) = self.client.send(req).await {
                            tracing::warn!(error = %e, "command request not sent");
                            self.failure(format!("the daemon was not reached: {e}"));
                        } else if pending_mode.is_some() {
                            self.mode_list_requested = pending_mode;
                        } else if let Some(id) = usage_request {
                            self.snapshot.begin_provider_usage(id);
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "command returned unparseable IPC value");
                        self.failure(format!(
                            "the command sent a request the daemon does not know: {e}"
                        ));
                    }
                }
                Ok((LoopControl::Continue, None))
            }

            CommandResult::UiAction(name) => {
                if name == "diagrams" {
                    self.open_diagrams();
                    return Ok((LoopControl::Continue, None));
                }
                if let Some(id) = name.strip_prefix("agent.control.") {
                    if self
                        .snapshot
                        .runs
                        .by_id
                        .get(id)
                        .is_some_and(|run| run["status"] == "running")
                    {
                        self.next_mode_picker_id += 1;
                        self.client
                            .send(ClientRequest::ListPermissionModes {
                                session_id: id.to_string(),
                                picker_id: Some(self.next_mode_picker_id),
                            })
                            .await?;
                        self.mode_list_requested = Some((id.to_string(), self.next_mode_picker_id));
                    } else {
                        self.warning("That child is no longer running.");
                    }
                    return Ok((LoopControl::Continue, None));
                }
                let observe_only = name.strip_prefix("agent.observe.");
                if let Some(id) = observe_only.or_else(|| name.strip_prefix("agent.open.")) {
                    if observe_only.is_some()
                        && !self
                            .snapshot
                            .runs
                            .by_id
                            .get(id)
                            .is_some_and(|row| row["status"] == "running")
                    {
                        self.warning("That child is no longer running.");
                        return Ok((LoopControl::Continue, None));
                    }
                    // A child, running or finished, opens as a view inside the
                    // parent's attachment: a running one live, a finished one
                    // from its saved transcript. The parent is never left.
                    if !self.snapshot.runs.by_id.contains_key(id) {
                        self.warning("agent not available in this session");
                        return Ok((LoopControl::Continue, None));
                    }
                    self.leave_child_observation().await?;
                    if self.snapshot.session_id.is_some() {
                        self.begin_child_observation(id.to_string()).await?;
                    }
                    return Ok((LoopControl::Continue, None));
                }
                if name == "agent.main" {
                    self.leave_child_observation().await?;
                    return Ok((LoopControl::Continue, None));
                }
                if name == "agent.back" {
                    let control = Box::pin(self.dispatch_action(UiAction::AgentBack)).await?;
                    return Ok((control, None));
                }
                if let Some(action) = resolve_named_action(&name) {
                    return Ok((LoopControl::Continue, Some(action)));
                }
                // A slash command, as if it were typed: the palette and help
                // pick one this way.
                if name.starts_with('/') {
                    return Ok((
                        LoopControl::Continue,
                        Some(UiAction::Command { line: name }),
                    ));
                }
                // Special cases not in named action map.
                match name.as_str() {
                    "reconnect" => {
                        self.reconnect_now()?;
                        Ok((LoopControl::Continue, None))
                    }
                    "restart_client" | "restart_client.keep" | "restart_client.regular" => {
                        if let Err(error) = self.restart_client(&name).await {
                            self.failure(format!("Could not restart: {error}"));
                        }
                        Ok((LoopControl::Continue, None))
                    }
                    "restart_daemon" => {
                        self.restart_daemon().await?;
                        Ok((LoopControl::Continue, None))
                    }
                    // The yes to leaving a session that ends with it.
                    "session.leave" => {
                        Box::pin(self.leave_confirmed()).await?;
                        Ok((LoopControl::Continue, None))
                    }
                    "session.stay" => {
                        self.leave_declined();
                        Ok((LoopControl::Continue, None))
                    }
                    "open_provider_picker" | "open-provider-picker" => {
                        // The provider picker is the `picker.provider`
                        // surface's built-in, drawn by the UI's Lua.
                        self.lua.open_builtin_picker("provider")?;
                        Ok((LoopControl::Continue, None))
                    }
                    "open_model_picker" | "open-model-picker" => {
                        // The model picker is the `picker.model` surface's
                        // built-in, drawn by the UI's Lua.
                        self.lua.open_builtin_picker("model")?;
                        Ok((LoopControl::Continue, None))
                    }
                    "inspect.begin" => {
                        self.inspection_toggle();
                        Ok((LoopControl::Continue, None))
                    }
                    "inspect.end" => {
                        self.inspection_off();
                        Ok((LoopControl::Continue, None))
                    }
                    _ => {
                        tracing::debug!(action = %name, "unrecognized named action from command result");
                        Ok((LoopControl::Continue, None))
                    }
                }
            }

            CommandResult::Modal(value) => {
                let kind = value
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("custom")
                    .to_string();
                self.surface.modal_stack.push(kind);
                Ok((LoopControl::Continue, None))
            }

            CommandResult::Notice(text) => {
                self.notice(text);
                Ok((LoopControl::Continue, None))
            }

            CommandResult::Report(block) => {
                self.report(block);
                Ok((LoopControl::Continue, None))
            }

            CommandResult::None => Ok((LoopControl::Continue, None)),
        }
    }

    pub(crate) async fn interrupt_for_queue(&mut self) -> Result<LoopControl> {
        if let Some(session_id) = self.snapshot.session_id.clone() {
            let (id, _) = self
                .interrupt_transition
                .get_or_insert_with(|| (uuid::Uuid::new_v4().to_string(), false));
            self.client
                .send(ClientRequest::InterruptForQueue {
                    session_id,
                    transition_id: Some(id.clone()),
                })
                .await?;
            self.snapshot.daemon.status = "cancelling\u{2026}".to_string();
        }
        Ok(LoopControl::Continue)
    }

    pub(crate) async fn handle_cancel_or_exit(&mut self) -> Result<LoopControl> {
        if self.snapshot.observation.is_some() {
            return self.cancel_in_child_view().await;
        }
        if self.is_agent_running() {
            // Cancel the current turn but keep what waits: the daemon starts
            // the next queued message once the turn has ended.
            if let Some(session_id) = self.snapshot.session_id.clone() {
                self.client
                    .send(ClientRequest::CancelTurn { session_id })
                    .await?;
            }
            self.snapshot.daemon.status = "cancelling\u{2026}".to_string();
            return Ok(LoopControl::Continue);
        }
        if self.dismiss_modal() {
            return Ok(LoopControl::Continue);
        }
        if self.second_press("Press Ctrl-C again to exit") {
            return Ok(LoopControl::Exit);
        }
        Ok(LoopControl::Continue)
    }

    /// Ctrl-C in a child's view, as in any session but on the child: it
    /// interrupts the child's running turn (`CancelTurn` of the child),
    /// which ends its run as cancelled, never stopped for good, so a
    /// message runs it again. It never cancels the main session's turn and
    /// never quits: with the child idle, a modal closes, and a double press
    /// goes up a level.
    async fn cancel_in_child_view(&mut self) -> Result<LoopControl> {
        if self.snapshot.viewed_child_running() {
            if let Some(session_id) = self.snapshot.input_session_id().map(str::to_string) {
                self.client
                    .send(ClientRequest::CancelTurn { session_id })
                    .await?;
            }
            self.snapshot.daemon.status = "cancelling\u{2026}".to_string();
            return Ok(LoopControl::Continue);
        }
        if self.dismiss_modal() {
            return Ok(LoopControl::Continue);
        }
        if self.second_press("Press Ctrl-C again to go back") {
            self.snapshot.daemon.status = "ready".to_string();
            self.go_up_a_level().await?;
        }
        Ok(LoopControl::Continue)
    }

    /// Close the top modal, unless it is an approval. Returns whether one
    /// closed.
    fn dismiss_modal(&mut self) -> bool {
        if let Some(top) = self.surface.modal_stack.last()
            && top != "approval"
        {
            self.surface.modal_stack.pop();
            return true;
        }
        false
    }

    /// Whether this Ctrl-C is the second of a double press. The first arms
    /// the window and says `status`; the second disarms it.
    fn second_press(&mut self, status: &str) -> bool {
        let now = Instant::now();
        match self.cancel_deadline {
            Some(deadline) if now < deadline => {
                self.cancel_deadline = None;
                true
            }
            _ => {
                self.cancel_deadline = Some(now + self.timing().cancel_double_press);
                self.snapshot.daemon.status = status.to_string();
                false
            }
        }
    }
}

/// The commands only the owner's own typing runs, by the name typed.
pub(crate) fn is_owner_command(name: &str) -> bool {
    matches!(name, "selfdev" | "swap" | "monitor")
}

/// The requests only the owner's own typing may send: self-dev rights and a
/// swap's cancel. Neither `rb.ui.ipc` nor a Lua command result carries them.
pub(crate) fn owner_only(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::SetSelfDev { .. }
            | ClientRequest::CancelSwap { .. }
            | ClientRequest::OpenSession { self_dev: true, .. }
    )
}

/// Whether `request` writes the user's `settings.json`, which a project's
/// code may not send: it could set what a project may not, such as auto's
/// reviewer, for every session. `rb.ui.ipc.send` checks who calls; a
/// command's result, which names no caller, never sends it.
pub(crate) fn saves_settings(request: &ClientRequest) -> bool {
    matches!(request, ClientRequest::SetSettings { .. })
}

impl TuiRuntime {
    /// `/selfdev [on|off]` and `/swap cancel`, for the line the owner typed.
    /// `None` for any other command. A line a Lua callback ran is refused.
    async fn owner_command(
        &mut self,
        name: &str,
        args: &[String],
        input: &str,
        session_id: &str,
    ) -> Result<Option<LoopControl>> {
        // The word the owner typed decides, not the command it resolves to:
        // no alias reaches an owner command, and no owner command name runs
        // anything else.
        let typed = input
            .trim_start()
            .strip_prefix('/')
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or("");
        if !is_owner_command(typed) {
            if is_owner_command(name) {
                self.warning(format!(
                    "/{name} runs only as /{name}, typed in the input box"
                ));
                return Ok(Some(LoopControl::Continue));
            }
            return Ok(None);
        }
        let name = typed;
        if self.lua_ui.owner_line.as_deref() != Some(input) {
            self.warning(format!(
                "/{name} runs only when you type it in the input box"
            ));
            return Ok(Some(LoopControl::Continue));
        }
        self.lua_ui.owner_line = None;
        let request = match (name, args.first().map(String::as_str)) {
            ("selfdev", Some(state @ ("on" | "off"))) => ClientRequest::SetSelfDev {
                session_id: session_id.to_string(),
                enabled: state == "on",
            },
            ("selfdev", None) => {
                let on = self.snapshot.status.self_dev;
                self.notice(format!(
                    "self-dev is {} for this session: /selfdev on|off",
                    if on { "on" } else { "off" }
                ));
                return Ok(Some(LoopControl::Continue));
            }
            ("monitor", Some("cancel")) if args.len() == 2 => ClientRequest::CancelMonitor {
                session_id: session_id.to_string(),
                monitor_id: args[1].clone(),
            },
            ("swap", Some("cancel")) => ClientRequest::CancelSwap {
                generation: self
                    .snapshot
                    .daemon
                    .swap
                    .as_ref()
                    .map(|event| event.generation()),
            },
            _ => {
                self.warning(format!(
                    "usage: {}",
                    match name {
                        "selfdev" => "/selfdev [on|off]",
                        "monitor" => "/monitor cancel <id>",
                        _ => "/swap cancel",
                    }
                ));
                return Ok(Some(LoopControl::Continue));
            }
        };
        self.client.send(request).await?;
        Ok(Some(LoopControl::Continue))
    }
}
