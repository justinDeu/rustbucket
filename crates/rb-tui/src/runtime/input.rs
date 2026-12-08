use super::win_input::edit;
use super::*;

impl TuiRuntime {
    pub(crate) async fn handle_key(&mut self, key: KeyEvent) -> Result<LoopControl> {
        if self.surface.input.text.is_empty() {
            self.lua_ui.lua_wrote_input = false;
        }
        self.lua_ui.key_event = true;
        let result = self.handle_key_outer(key).await;
        self.lua_ui.key_event = false;
        result
    }

    async fn handle_key_outer(&mut self, key: KeyEvent) -> Result<LoopControl> {
        // The key hints idle at the cost of this check. A key that comes
        // while a chord waits ends the wait: the chord resolves, or waits for
        // another key, which updates the hints when they are up.
        if !self.lua_ui.key_hint.is_active() || key.kind == KeyEventKind::Release {
            self.handle_key_inner(key).await
        } else {
            let was_shown = std::mem::take(&mut self.lua_ui.key_hint).shown;
            self.lua_ui.hints_were_up = was_shown;
            let result = self.handle_key_inner(key).await;
            self.lua_ui.hints_were_up = false;
            if was_shown {
                self.chord_resolved(self.lua_ui.key_hint.due.is_some());
            }
            result
        }
    }

    async fn handle_key_inner(&mut self, key: KeyEvent) -> Result<LoopControl> {
        // A window on top of the focus stack takes the key first, unless a
        // native approval, a daemon question, a legacy overlay or a native
        // picker (the session, model, provider and file pickers) owns input:
        // those draw over the windows and park them.
        let approval_active =
            self.surface.mode == "approval" && !self.snapshot.approval.batch.is_empty();
        // `/inspect` is modal: while it runs, the crosshair owns the keyboard.
        // Native safety UI still wins — it draws over the inspection's float.
        if !approval_active && !self.question_open() && self.surface.inspection.is_some() {
            return Ok(self.handle_inspect_key(key));
        }
        if !approval_active
            && !self.question_open()
            && !self.lua_overlay_open()
            && !self.native_overlay_open()
            && let Some(control) = self.route_window_key(key).await?
        {
            return Ok(control);
        }
        // A focused panel's `input` node edits next.
        if !approval_active
            && !self.question_open()
            && !self.lua_overlay_open()
            && let Some(control) = self.route_panel_field_key(key).await?
        {
            return Ok(control);
        }
        if self.snapshot.observation.is_none() {
            // The view moved off the child without the way back (a session
            // switch): the main session's draft returns all the same.
            self.restore_parent_draft();
        }
        if self.snapshot.observation.is_some() {
            // Resolve data-only observation bindings, never Lua callbacks. Native
            // Escape remains an unconditional way back to the parent's surface.
            if key.kind == KeyEventKind::Release {
                return Ok(LoopControl::Continue);
            }
            // A panel that holds the keys (the agent list) is driven by its
            // own bindings, in the child's view as in the main one. Esc
            // still leaves the view.
            if key.code != KeyCode::Esc && self.focus_captures_keys() {
                return self.handle_non_menu_key(key).await;
            }
            if key.code != KeyCode::Esc
                && let Some(chord) = key_event_to_chord(key)
            {
                self.push_chord(chord);
                let resolution = self.lua.registries.keymaps.lock().unwrap().resolve(
                    "observation",
                    None,
                    self.key_buf.as_slice(),
                );
                match resolution {
                    KeyResolution::Pending => return Ok(LoopControl::Continue),
                    KeyResolution::Match(binding) => {
                        self.reset_chord();
                        if matches!(
                            binding.action,
                            UiAction::ObservationNext
                                | UiAction::ObservationPrevious
                                | UiAction::ObservationParent
                                | UiAction::Noop
                                | UiAction::Scroll { .. }
                                | UiAction::Page { .. }
                        ) {
                            return self.dispatch_action(binding.action).await;
                        }
                        return Ok(LoopControl::Continue);
                    }
                    KeyResolution::None => self.reset_chord(),
                }
            }
            // The parent's draft and approval route stay intact.
            if key.code != KeyCode::Esc && self.steer_target().is_some() {
                return self.handle_steer_key(key).await;
            }
            match key.code {
                KeyCode::Esc => self.leave_child_observation().await?,
                KeyCode::Enter | KeyCode::Char(_) if self.observed_child_finished() => {
                    self.tell_child_finished();
                }
                KeyCode::Enter => {
                    self.notice("Read-only observation: Esc returns to the parent.");
                }
                KeyCode::PageUp | KeyCode::PageDown => {
                    let pages = if key.code == KeyCode::PageUp { -1 } else { 1 };
                    return self
                        .dispatch_action(UiAction::Page {
                            panel: "transcript".into(),
                            pages,
                        })
                        .await;
                }
                _ => {}
            }
            return Ok(LoopControl::Continue);
        }
        // The popup Esc closed stays closed only for the text it was closed
        // at. Once the text has changed it may open again.
        if self
            .surface
            .autocomplete_dismissed
            .as_ref()
            .is_some_and(|text| *text != self.surface.input.text)
        {
            self.surface.autocomplete_dismissed = None;
        }

        // A question the daemon waits on takes the keys: the card is drawn
        // in Lua but driven by the runtime, out of reach of the Lua keymap.
        if self.question_open() {
            if let Some(control) = self.handle_question_key(key).await? {
                return Ok(control);
            }
            // The question delegates Ctrl+C to native cancellation, never to
            // a parked overlay or the hidden input draft.
            return self.handle_cancel_or_exit().await;
        }

        // Park overlays while a native approval owns the visible keys.
        let approval_active =
            self.surface.mode == "approval" && !self.snapshot.approval.batch.is_empty();
        if !approval_active && self.lua_overlay_open() {
            return self.handle_lua_overlay_key(key).await;
        }

        // The feedback for a plan takes every key while it is typed.
        if self.surface.approval_feedback.is_some() {
            return self.handle_feedback_key(key).await;
        }

        // The ways out (cancel, quit, suspend) and the keys bound to nothing
        // resolve through the keymap ahead of the picker handlers below and
        // the approval quiet gap. They answer no card and edit no input.
        if let Some(chord) = key_event_to_chord(key) {
            let action = {
                let keymaps = self.lua.registries.keymaps.lock().unwrap();
                keymaps.interrupt_action(&self.surface.mode, self.surface.focus.as_deref(), &chord)
            };
            if let Some(action) = action {
                self.reset_chord();
                return self.dispatch_action(action).await;
            }
            // A callback can unbind every way out after the load check ran
            // (`rb.ui.keymap.clear()`, `unset`). Ctrl+C then still leaves, so
            // a config cannot lock the user in. A Ctrl+C the config bound to
            // something else is its choice, and stays. A plugin's Ctrl+C is
            // not the user's choice, so the fallback still runs over it.
            if chord.ctrl && !chord.alt && !chord.shift && chord.key == "c" && {
                let keymaps = self.lua.registries.keymaps.lock().unwrap();
                !keymaps.mode_has_exit(&self.surface.mode)
                    && !keymaps.bound_by_the_user(&self.surface.mode, &chord)
            } {
                self.reset_chord();
                return self.dispatch_action(UiAction::ClearOrCancel).await;
            }
        }

        // A key held down or let go answers no card: only a press acts, and
        // a card that came up while the user typed takes no key until the
        // typing stops — a `y` meant for the input must not approve.
        if self.surface.mode == "approval" {
            if key.kind != KeyEventKind::Press {
                return Ok(LoopControl::Continue);
            }
            if !self.surface.approval_quiet.admit(Instant::now()) {
                return Ok(LoopControl::Continue);
            }
            // The minimal fallback card, drawn when a Lua card failed: it
            // takes nothing but its own three keys.
            if self.surface.approval_fallback {
                return self.approval_fallback_key(key).await;
            }
        }

        self.handle_non_menu_key(key).await
    }

    /// Whether the focused panel takes the keys that nothing binds
    /// (`captures_keys`). The frame gives the focus back to the
    /// input when the panel is not on screen.
    pub(crate) fn focus_captures_keys(&self) -> bool {
        let Some(focus) = self.surface.focus.as_deref() else {
            return false;
        };
        self.lua
            .registries
            .panels
            .lock()
            .unwrap()
            .get(focus)
            .is_some_and(|panel| panel.captures_keys && panel.enabled)
    }

    /// What `rb.ui.focus.input()` asks Lua for: a panel that holds the keys
    /// hands the keyboard back to the input, with its text and cursor as
    /// they were. Typed and pasted text does this, because a character is
    /// meant for the message, not for the panel.
    pub(crate) fn release_capturing_panel(&mut self) {
        if self.focus_captures_keys() {
            self.focus_panel(None);
            self.settle_focus();
        }
    }

    /// A key while the input steers the child on screen. It edits the draft
    /// the way insert mode does, through the insert keymap's `input.*`
    /// actions, and Enter sends the draft to the child. A binding that is
    /// neither an input action nor a Lua action registered for a child's view
    /// does nothing here: the view grants no other authority.
    async fn handle_steer_key(&mut self, key: KeyEvent) -> Result<LoopControl> {
        let Some(chord) = key_event_to_chord(key) else {
            return Ok(LoopControl::Continue);
        };
        self.push_chord(chord);
        let resolution = self.lua.registries.keymaps.lock().unwrap().resolve(
            "insert",
            None,
            self.key_buf.as_slice(),
        );
        match resolution {
            KeyResolution::Pending => {
                self.chord_is_pending();
                Ok(LoopControl::Continue)
            }
            KeyResolution::Match(binding) => {
                self.reset_chord();
                match binding.action {
                    UiAction::Input(action) => self.dispatch_action(UiAction::Input(action)).await,
                    // The agent list hangs off Down from this input.
                    action if self.observation_action(&action) => {
                        self.dispatch_action(action).await
                    }
                    _ => Ok(LoopControl::Continue),
                }
            }
            KeyResolution::None => {
                let chord = self.key_buf.as_slice().last().cloned();
                self.reset_chord();
                if let Some(c) = chord.and_then(|chord| chord_to_char(&chord)) {
                    self.insert_into_input(&c.to_string());
                }
                Ok(LoopControl::Continue)
            }
        }
    }

    /// Send the draft to the child on screen and clear the box. A draft the
    /// daemon could not be asked for stays, so nothing typed is lost.
    async fn send_steer_draft(&mut self, child_id: String) -> Result<LoopControl> {
        let message = self.surface.input.text.trim().to_string();
        if message.is_empty() {
            return Ok(LoopControl::Continue);
        }
        if self.send_child_steer(&child_id, &message).await? {
            self.surface.input = InputState::default();
        }
        Ok(LoopControl::Continue)
    }

    async fn handle_non_menu_key(&mut self, key: KeyEvent) -> Result<LoopControl> {
        // Transcript search mode: intercept all keys for query editing. Sits
        // above the Esc-while-running cancel so Esc exits search instead of
        // cancelling an in-flight turn.
        if self.surface.mode == "search" {
            return self.handle_search_key(key).await;
        }

        // Code-block selection mode: intercept navigation keys.
        if self.surface.mode == "codeblock" {
            return self.handle_codeblock_key(key).await;
        }

        // Transcript search is bound to `<C-f>` via the keymap (see
        // keymaps.lua), NOT to `/`. A bare `/` must always type into the input
        // so slash commands (`/help`, `/model`, ...) work — they start with a
        // `/` on an empty input, which a `/`-to-search binding would hijack.

        // Convert to KeyChord.
        let Some(chord) = key_event_to_chord(key) else {
            return Ok(LoopControl::Continue);
        };

        // Kick off a one-time fetch for dynamic arg sources (models/modes/
        // providers) the moment the user starts completing one.
        if self.surface.mode == "insert" {
            self.ensure_arg_completion_data().await?;
        }

        // Completion owns Tab before the insert keymap; bindings are fallbacks
        // only. Never act on a hidden draft in normal or approval mode.
        let captured = self.focus_captures_keys();
        if self.surface.mode == "insert" && !chord.ctrl && !chord.alt && !captured {
            let items = self.compute_autocomplete_items();
            if !items.is_empty() {
                match chord.key.as_str() {
                    "tab" => {
                        self.reset_chord();
                        return self
                            .dispatch_action(UiAction::AutocompleteAccept { submit: false })
                            .await;
                    }
                    "enter" => {
                        self.reset_chord();
                        return self
                            .dispatch_action(UiAction::AutocompleteAccept { submit: true })
                            .await;
                    }
                    // Esc closes the popup and leaves the text as typed. With
                    // a turn running or waiting, Esc interrupts instead, so
                    // the guard stays here and not on the action itself.
                    "esc"
                        if self.surface.mode == "insert"
                            && !self.is_agent_running()
                            && self.snapshot.queue.is_empty() =>
                    {
                        self.reset_chord();
                        return self.dispatch_action(UiAction::AutocompleteClose).await;
                    }
                    "up" | "backtab" => {
                        self.reset_chord();
                        return self.dispatch_action(UiAction::AutocompletePrev).await;
                    }
                    "down" => {
                        self.reset_chord();
                        return self.dispatch_action(UiAction::AutocompleteNext).await;
                    }
                    _ => {}
                }
            }
        }

        // Push onto key sequence buffer.
        self.push_chord(chord);

        // Resolve via keymaps. The quiet gap above has already passed, and a
        // choice still goes through the card's own checks.
        let mode = self.surface.mode.clone();
        let context = self.surface.focus.clone();
        let resolution = {
            let keymaps = self.lua.registries.keymaps.lock().unwrap();
            keymaps.resolve(&mode, context.as_deref(), self.key_buf.as_slice())
        };

        match resolution {
            KeyResolution::Match(binding) => {
                self.reset_chord();
                // A panel that captures keys has the keyboard: the input's
                // editing keys, bound for every context, are not its keys.
                if captured
                    && binding.key.context.is_none()
                    && matches!(binding.action, UiAction::Input(_))
                {
                    return Ok(LoopControl::Continue);
                }
                return self.dispatch_action(binding.action).await;
            }
            KeyResolution::Pending => {
                // Wait for more keys, and say what they can be if they take
                // long.
                self.chord_is_pending();
                return Ok(LoopControl::Continue);
            }
            KeyResolution::None => {
                // If we're in insert mode and the chord is a printable char,
                // feed it to the input buffer.
                let chord = self.key_buf.as_slice().last().cloned();
                self.reset_chord();
                // Only insert mode feeds unrecognized printable chords to the
                // input. In normal mode they are swallowed so navigation keys
                // never leak into the input buffer.
                if self.surface.mode == "insert"
                    && let Some(c) = chord.and_then(|ch| chord_to_char(&ch))
                {
                    if captured {
                        // A panel that holds the keys and binds nothing for a
                        // plain character was not what the user meant to
                        // drive: typing hands the keyboard back to the input
                        // (`rb.ui.focus.input`), and the key lands in the
                        // draft as if typed there. Chords with Ctrl or Alt
                        // stay dropped (`chord_to_char` refuses them), and a
                        // read-only child view takes the key only while its
                        // input can steer the child.
                        if self.snapshot.observation.is_some() {
                            if self.steer_target().is_none() {
                                return Ok(LoopControl::Continue);
                            }
                            self.release_capturing_panel();
                            self.insert_into_input(&c.to_string());
                            return Ok(LoopControl::Continue);
                        }
                        self.release_capturing_panel();
                    }
                    let is_at_trigger = c == '@';
                    self.surface.input.text.insert(self.surface.input.cursor, c);
                    self.surface.input.cursor += c.len_utf8();

                    // Open the file picker on `@` in insert mode, through the
                    // surface machinery: a replacement of `picker.file` takes
                    // it over, and the shipped opener draws it with the kit.
                    if is_at_trigger {
                        self.before_lua();
                        self.lua.open_builtin_picker("file")?;
                    }
                    self.surface.autocomplete_selected = 0;
                    // Re-check after insertion: a space may have transitioned
                    // the context from Command to Argument, so prefetch arg
                    // data now rather than waiting for the next keystroke.
                    self.ensure_arg_completion_data().await?;
                }
            }
        }

        Ok(LoopControl::Continue)
    }

    /// Send what is in the input box. A message goes to the daemon with
    /// `delivery`, which says what it does when a turn runs and starts a
    /// turn when none does, so the terminal never has to guess which. A slash
    /// command is the terminal's own: during a turn it runs at once or waits
    /// for the turn to end, depending on the command.
    async fn submit_input(&mut self, delivery: Delivery) -> Result<LoopControl> {
        // Offline, a message has nowhere to go. Leave it in the box so it is
        // sent once the link is back. A slash command typed after a draft
        // does not start the box, so the palette is the way to run one
        // without losing the draft.
        let is_command = self.is_command_input(self.surface.input.text.trim());
        if !self.link_connected() && !is_command {
            self.snapshot.daemon.status = "offline: your message is kept. \
                 Ctrl-P opens the command palette (reconnect, exit)"
                .to_string();
            return Ok(LoopControl::Continue);
        }
        let raw = std::mem::take(&mut self.surface.input.text);
        self.surface.input.cursor = 0;
        let input = raw.trim().to_string();
        if input.is_empty() {
            return Ok(LoopControl::Continue);
        }

        // A chip with no picture behind it would reach the model as a name
        // for something it never gets, and nothing would say so. The message
        // stays in the box.
        let orphans = if is_command {
            Vec::new()
        } else {
            self.chips_without_pictures(&input)
        };
        if !orphans.is_empty() {
            self.notice(format!(
                "not sent: {} has no picture. Paste it again, or delete it from the message.",
                orphans.join(", ")
            ));
            self.surface.input.cursor = input.len();
            self.surface.input.text = input;
            return Ok(LoopControl::Continue);
        }
        // The owner typed this line only when a key's built-in submit sent it
        // and no Lua wrote into the box since it was last empty.
        let owner = self.lua_ui.key_event && !self.lua_ui.lua_wrote_input;
        self.lua_ui.lua_wrote_input = false;
        // An owner command line the owner did not type stays out of the
        // history: recalled with Up, it would read as typed.
        let typed_word = input
            .strip_prefix('/')
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or("");
        if owner || !(is_command && super::is_owner_command(typed_word)) {
            self.surface.history.push(input.clone());
        }
        if is_command {
            self.lua_ui.owner_line = owner.then(|| input.clone());
            let result = self.run_or_defer(input).await;
            self.lua_ui.owner_line = None;
            return result;
        }
        let Some(input) = self.apply_submit_hooks(input).await? else {
            return Ok(LoopControl::Continue);
        };
        self.send_input(input, delivery).await
    }

    /// Let the `rb.ui.on_submit` functions see a message before it is sent.
    /// `None` when they sent it elsewhere (to a child) or left nothing to
    /// send.
    async fn apply_submit_hooks(&mut self, input: String) -> Result<Option<String>> {
        if !self.lua.has_submit_hooks() {
            return Ok(Some(input));
        }
        self.before_lua();
        let ctx = serde_json::json!({ "session_id": self.snapshot.session_id });
        let (outcome, errors) = self.lua.run_submit_hooks(&input, &ctx);
        self.report_handler_errors(errors);
        match outcome {
            crate::lua::SubmitOutcome::Pass => Ok(Some(input)),
            crate::lua::SubmitOutcome::Rewrite(text) => {
                let text = text.trim().to_string();
                Ok((!text.is_empty()).then_some(text))
            }
            crate::lua::SubmitOutcome::Steer { child_id, message } => {
                self.send_child_steer(&child_id, &message).await?;
                Ok(None)
            }
        }
    }

    /// Ask the daemon to deliver `input` to the session as `delivery`.
    async fn send_input(&mut self, input: String, delivery: Delivery) -> Result<LoopControl> {
        let session_id = self
            .snapshot
            .session_id
            .clone()
            .ok_or_else(|| anyhow!("missing session id"))?;

        // Extract @-file mentions and read each into a structured payload.
        // The raw typed text is sent as-is; the daemon assembles the
        // file-mention blocks ahead of the text block. Files that don't
        // exist / are binary are skipped (no block), preserving the typed
        // text intact.
        let found = match self.snapshot.working_dir.as_deref() {
            Some(cwd) => build_mention_payloads(
                &input,
                std::path::Path::new(cwd),
                &self.snapshot.mcp.resources,
            ),
            None => Mentions::default(),
        };
        // Pasted pictures first, in the order of their chips, then the ones
        // named with `@path`.
        let attachments = self.take_attachments(&input);
        let mut images: Vec<ImageInput> = attachments.iter().map(|a| a.image.clone()).collect();
        images.extend(found.images);

        // A message that starts a turn flips the streaming-waiting flag
        // *before* the IPC send so the first redraw after submit already
        // shows the "Thinking..." spinner — the daemon's
        // AssistantMessageStart event might not arrive for several hundred
        // milliseconds. One that joins a turn leaves the spinner as it is.
        if !self.is_agent_running() {
            self.surface.waiting_since = Some(Instant::now());
            self.snapshot.transcript.streaming.waiting = true;
            self.snapshot.daemon.status = "streaming".to_string();
        } else if delivery == Delivery::Interrupt {
            self.snapshot.daemon.status = "interrupting\u{2026}".to_string();
        }
        // The id is fixed here and kept until the daemon acknowledges the
        // message: a resend after a disconnect in between carries the same
        // id, and the daemon admits an id once, so one the lost link did
        // deliver comes back a duplicate, never a second message.
        let client_msg_id = format!("tui-{}", uuid::Uuid::new_v4());
        let submission = PendingSubmission {
            session_id: session_id.clone(),
            client_msg_id: client_msg_id.clone(),
            content: input.clone(),
            mentions: found.files.clone(),
            images: images.clone(),
            delivery,
            attachments,
            rejected: false,
        };
        // Even a failed write can have reached the daemon. Keep the same id
        // rather than returning an editable draft that would get a new id.
        self.surface.pending_submissions.push(submission);
        if let Err(e) = self
            .client
            .send(ClientRequest::SubmitInput {
                session_id,
                content: input,
                mentions: found.files,
                images,
                delivery,
                client_msg_id,
            })
            .await
        {
            self.surface.waiting_since = None;
            self.snapshot.transcript.streaming.waiting = false;
            self.snapshot.daemon.status =
                format!("admission unknown; message kept for reconnect: {e}");
            self.notice("Message and images retained until admission is confirmed; reconnect retries the same message id.");
        }
        Ok(LoopControl::Continue)
    }

    /// Put a message back that never left the terminal, the way a pull-back
    /// returns one the daemon held: the text in the box, the pictures under
    /// their chips again.
    fn restore_unsent(&mut self, text: &str, attachments: Vec<Attachment>) {
        let text = self.restore_attachments(text, attachments);
        let input = &mut self.surface.input;
        if input.text.is_empty() {
            input.text = text.to_string();
            input.cursor = input.text.len();
        } else {
            input.text.insert_str(0, &format!("{text}\n"));
            input.cursor = text.len();
        }
        self.surface.autocomplete_selected = 0;
    }

    /// A rejection is final, unlike a transport failure. Never replay it.
    pub(crate) fn submission_rejected(&mut self, session_id: &str, client_msg_id: &str) {
        if let Some(pending) = self.surface.pending_submissions.iter_mut().find(|pending| {
            pending.session_id == session_id && pending.client_msg_id == client_msg_id
        }) {
            pending.rejected = true;
        }
        self.restore_rejected_submissions();
    }

    fn restore_rejected_submissions(&mut self) {
        let mut at = 0;
        while at < self.surface.pending_submissions.len() {
            let pending = &self.surface.pending_submissions[at];
            if pending.rejected && self.snapshot.session_id.as_ref() == Some(&pending.session_id) {
                let pending = self.surface.pending_submissions.remove(at);
                self.restore_unsent(&pending.content, pending.attachments);
            } else {
                at += 1;
            }
        }
    }

    /// Replay only input for the currently attached session. Socket writes
    /// never remove entries: only the daemon's admission decision does.
    pub(crate) async fn retry_pending_submissions(&mut self) {
        self.restore_rejected_submissions();
        for pending in self.surface.pending_submissions.clone() {
            if pending.rejected || self.snapshot.session_id.as_ref() != Some(&pending.session_id) {
                continue;
            }
            let request = ClientRequest::SubmitInput {
                client_msg_id: pending.client_msg_id,
                session_id: pending.session_id,
                content: pending.content,
                mentions: pending.mentions,
                images: pending.images,
                delivery: pending.delivery,
            };
            if let Err(e) = self.client.send(request).await {
                self.notice(format!(
                    "message retained awaiting admission; retry failed: {e}"
                ));
            }
        }
    }

    /// The daemon answered for `client_msg_id`: nothing waits to resend it.
    pub(crate) fn submission_acknowledged(&mut self, session_id: &str, client_msg_id: &str) {
        self.surface.pending_submissions.retain(|pending| {
            pending.session_id != session_id || pending.client_msg_id != client_msg_id
        });
    }

    /// Take back the newest message or command that still waits, into the
    /// input box. A command is the terminal's, so it comes back at once. A
    /// message is the daemon's: it comes back when the daemon says it
    /// removed it, because it may have been delivered since. Returns whether
    /// there was anything to take.
    pub(crate) async fn pull_back_last_pending(&mut self) -> Result<bool> {
        if let Some(command) = self.surface.deferred_commands.pop() {
            self.restore_to_input(&command, &[]);
            return Ok(true);
        }
        let Some(item) = self
            .snapshot
            .queue
            .iter()
            .rev()
            .find(|item| !self.surface.pulling_back.contains(&item.client_msg_id))
            .cloned()
        else {
            return Ok(false);
        };
        let Some(session_id) = self.snapshot.session_id.clone() else {
            return Ok(false);
        };
        self.surface.pulling_back.push(item.client_msg_id.clone());
        self.client
            .send(ClientRequest::RemoveQueued {
                session_id,
                client_msg_id: item.client_msg_id,
            })
            .await?;
        Ok(true)
    }

    /// Put a message a pull-back returned in the input box with its
    /// pictures: in an empty box it is the text, otherwise it goes in front
    /// of the draft on a line of its own.
    pub(crate) fn restore_to_input(
        &mut self,
        text: &str,
        images: &[rb_schema::transcript::ImageRef],
    ) {
        let text = &self.restore_message(text, images);
        let input = &mut self.surface.input;
        if input.text.is_empty() {
            input.text = text.to_string();
            input.cursor = input.text.len();
        } else {
            input.text.insert_str(0, &format!("{text}\n"));
            input.cursor = text.len();
        }
        self.surface.autocomplete_selected = 0;
    }

    pub(crate) async fn handle_input_action(&mut self, action: InputAction) -> Result<LoopControl> {
        // While a child's view is open the input steers that child: the
        // sending actions mean one thing, and the input keeps no history.
        let steering = self.steer_target();
        if let Some(child_id) = &steering
            && matches!(
                action,
                InputAction::Submit | InputAction::Queue | InputAction::SendNow
            )
        {
            return self.send_steer_draft(child_id.clone()).await;
        }
        match action {
            InputAction::Submit => return self.submit_input(Delivery::Steer).await,
            InputAction::Queue => return self.submit_input(Delivery::Queue).await,
            InputAction::SendNow => return self.submit_input(Delivery::Interrupt).await,

            InputAction::Clear => {
                self.surface.input.text.clear();
                self.surface.input.cursor = 0;
                // The pictures belong to the main session's draft.
                if steering.is_none() {
                    self.surface.attachments.clear();
                }
            }

            InputAction::InsertChar => {
                // InsertChar without a char is a no-op from the keymap path;
                // actual char insertion happens in handle_key for insert mode.
            }

            InputAction::InsertNewline => {
                let input = &mut self.surface.input;
                input.text.insert(input.cursor, '\n');
                input.cursor += 1;
            }

            // The editor the `input` node and the pickers share: by
            // grapheme, words as runs of non-whitespace.
            InputAction::DeleteBefore => {
                let input = &mut self.surface.input;
                edit::delete_before(&mut input.text, &mut input.cursor);
            }

            InputAction::DeleteAt => {
                let input = &mut self.surface.input;
                edit::delete_at(&mut input.text, &mut input.cursor);
            }

            InputAction::DeleteWordBefore => {
                let input = &mut self.surface.input;
                edit::delete_word_before(&mut input.text, &mut input.cursor);
            }

            InputAction::MoveLeft => {
                let input = &mut self.surface.input;
                input.cursor = edit::prev_grapheme(&input.text, input.cursor);
            }

            InputAction::MoveRight => {
                let input = &mut self.surface.input;
                input.cursor = edit::next_grapheme(&input.text, input.cursor);
            }

            InputAction::MoveUp => {
                let new_cursor = self.move_input_cursor_vertical(-1);
                let input = &mut self.surface.input;
                if let Some(new_cursor) = new_cursor {
                    input.cursor = new_cursor;
                } else if steering.is_some() {
                    // The input keeps no history while it steers a child.
                } else if input.text.is_empty()
                    && (!self.surface.deferred_commands.is_empty()
                        || !self.snapshot.queue.is_empty())
                {
                    // Take the most recent waiting message back into the
                    // input box so the user can edit or cancel it.
                    self.pull_back_last_pending().await?;
                } else if let Some(text) = self.surface.history.navigate_older(&input.text) {
                    input.text = text.to_string();
                    input.cursor = input.text.len();
                }
            }

            InputAction::MoveDown => {
                let new_cursor = self.move_input_cursor_vertical(1);
                let input = &mut self.surface.input;
                if let Some(new_cursor) = new_cursor {
                    input.cursor = new_cursor;
                } else if steering.is_none() {
                    let was_navigating = self.surface.history.is_navigating();
                    if let Some(text) = self.surface.history.navigate_newer() {
                        input.text = text.to_string();
                        input.cursor = input.text.len();
                    } else if was_navigating {
                        // Returned to draft.
                        let draft = self.surface.history.draft().to_string();
                        input.text = draft;
                        input.cursor = input.text.len();
                    }
                }
            }

            InputAction::MoveStart => {
                let input = &mut self.surface.input;
                // Move to start of current line, not the whole buffer.
                input.cursor = edit::line_start(&input.text, input.cursor);
            }

            InputAction::MoveEnd => {
                let input = &mut self.surface.input;
                // Move to end of current line, not the whole buffer.
                input.cursor = edit::line_end(&input.text, input.cursor);
            }
        }

        Ok(LoopControl::Continue)
    }

    /// Where the input cursor lands `delta` rows away, over the same wrap the
    /// input panel drew. `None` at the first or last row.
    fn move_input_cursor_vertical(&self, delta: isize) -> Option<usize> {
        let width = self.input_wrap_width();
        let input = &self.surface.input;
        let mut wrap = self.lua.registries.input_wrap.lock().unwrap();
        input_layout::move_vertical(
            &input.text,
            wrap.rows(&input.text, width),
            input.cursor,
            delta,
        )
    }

    /// The width the input panel wraps to. The panel publishes it on every
    /// render, so the cursor moves over the rows that are on screen. Before
    /// the first frame it is estimated from the default layout.
    pub(super) fn input_wrap_width(&self) -> usize {
        let published = self
            .surface
            .panel_state
            .get("input")
            .and_then(|state| state.get("content_width"))
            .and_then(|width| width.as_u64());
        if let Some(width) = published {
            return (width as usize).max(1);
        }

        let area = Rect::new(0, 0, 80, 24);
        let hidden = self.surface.hidden_panels.clone();
        let input_rect = {
            let layouts = self.lua.registries.layouts.lock().unwrap();
            layouts
                .solve_with_hidden("default", area, &hidden)
                .and_then(|rects| rects.get("input").copied())
        };

        let panel_width = input_rect.map(|r| r.width).unwrap_or(80);
        let options = self.lua.registries.options.lock().unwrap();
        input_layout::geometry(
            panel_width,
            &options.input.merged(self.input_state(), self.plan_mode()),
        )
        .content_width
    }

    /// The state the input box is in, the first that holds: dictation,
    /// search, observe, queued (busy with queued messages), busy, idle. The
    /// panel computes the same word in Lua; this is the runtime's mirror,
    /// for the widths it needs before a panel has rendered.
    pub(super) fn input_state(&self) -> &'static str {
        if self.snapshot.dictation.active {
            return "dictation";
        }
        if self.surface.mode == "search" {
            return "search";
        }
        if self.snapshot.observation_steerable() {
            return "observe";
        }
        if self.surface.waiting_since.is_some()
            || self.snapshot.transcript.streaming.tools_executing
        {
            return if self.snapshot.queued_messages.is_empty() {
                "busy"
            } else {
                "queued"
            };
        }
        "idle"
    }

    /// Whether plan mode is on, a flag on top of the input's state.
    pub(super) fn plan_mode(&self) -> bool {
        self.snapshot.permission.current_mode.as_deref() == Some("plan")
    }

    /// The terminal cursor style the input's cursor takes: the shape the
    /// `rb.opt.ui.input.cursor` option names for the surface mode, and the
    /// option's blink.
    pub(super) fn input_cursor_style(&self) -> Option<crate::terminal::CursorStyle> {
        let cursor = self.lua.registries.options.lock().ok()?.input.cursor;
        let shape = match self.reported_mode() {
            "normal" => cursor.normal,
            "search" => cursor.search,
            // A hosted picker's window holds the keyboard: its query line
            // takes the picker shape, like the native pickers do.
            "picker" => cursor.picker,
            _ => cursor.insert,
        };
        Some(crate::terminal::CursorStyle {
            shape,
            blink: cursor.blink,
        })
    }

    /// The terminal cursor style a picker's query line takes.
    pub(super) fn picker_cursor_style(&self) -> Option<crate::terminal::CursorStyle> {
        let cursor = self.lua.registries.options.lock().ok()?.input.cursor;
        Some(crate::terminal::CursorStyle {
            shape: cursor.picker,
            blink: cursor.blink,
        })
    }

    /// Run a slash command, or hold it back while a turn runs. One that only
    /// opens local UI or reads state runs at once: held back, its overlay
    /// would open later and take the keys typed meanwhile. One that needs the
    /// turn waits for it to end: a card at the bottom of the transcript shows
    /// it, and it runs on `TurnReady` once no message waits behind it. The
    /// daemon queues messages, not commands.
    pub(crate) async fn run_or_defer(&mut self, input: String) -> Result<LoopControl> {
        if self.is_agent_running() && !self.runs_during_turn(&input) {
            self.snapshot.daemon.status = self.deferred_status(&input);
            self.surface.deferred_commands.push(input);
            return Ok(LoopControl::Continue);
        }
        self.handle_user_input(input).await
    }

    /// Act on a line the user (or the TUI itself, for a plan handed to a new
    /// session) sends: a slash command runs, anything else goes to the
    /// session as a message.
    pub(crate) async fn handle_user_input(&mut self, input: String) -> Result<LoopControl> {
        let session_id = self
            .snapshot
            .session_id
            .clone()
            .ok_or_else(|| anyhow!("missing session id"))?;

        if input.starts_with('/') {
            return self.execute_command(&input, session_id).await;
        }
        self.send_input(input, Delivery::Steer).await
    }

    /// Whether `input` may run while a turn is in flight: a slash command
    /// registered with `during_turn` that says so, or one that names no
    /// command (the answer is a local error). Plain messages and the
    /// commands that need the turn wait for it.
    pub(super) fn runs_during_turn(&self, input: &str) -> bool {
        if !input.starts_with('/') {
            return false;
        }
        let (name, args, during_turn) = {
            let cmds = self.lua.registries.commands.lock().unwrap();
            match parse_slash(input, &cmds) {
                Ok((name, args)) => {
                    let spec = cmds.get(&name).filter(|spec| spec.enabled);
                    // A line that cannot run is answered at once, with its
                    // usage, instead of waiting for the turn to end.
                    if spec.is_some_and(|spec| spec.missing_required(&args).is_some()) {
                        return true;
                    }
                    let during_turn = spec.map(|spec| spec.during_turn.clone());
                    (name, args, during_turn)
                }
                Err(_) => return true,
            }
        };
        if self.stray_arguments(&name, &args).is_some() {
            return true;
        }
        match during_turn {
            Some(DuringTurn::Run) => true,
            Some(DuringTurn::Decide(callback_id)) => {
                let ctx = serde_json::json!({ "args": args, "input": input });
                match self.lua.call_string_callback(&callback_id, ctx) {
                    Ok(answer) => answer == "run",
                    Err(e) => {
                        tracing::warn!(error = %e, command = %name, "during_turn callback error");
                        false
                    }
                }
            }
            Some(DuringTurn::Queue) | None => false,
        }
    }

    /// Commands held back behind a turn were typed for the session being
    /// left. Run once the next session is ready they would act on a session
    /// they were not meant for, so they return to the input box, in order,
    /// and a notice says so. The messages the daemon queued stay with their
    /// session.
    pub(crate) fn return_queue_to_input(&mut self) {
        let deferred = std::mem::take(&mut self.surface.deferred_commands);
        // A submission still waiting for its acknowledgement belongs to the
        // session it was sent to, and may already be admitted there: it
        // stays with that session instead of being resent into another.
        // Pending submissions remain indexed by their originating session.
        // Returning to that session can retry the same id, never a new one.
        let text = deferred.join("\n");
        self.surface.input.cursor = text.len();
        self.surface.input.text = text;
        match deferred.len() {
            0 => {}
            1 => self.notice("1 queued command was not run. It is in the input box."),
            n => self.notice(format!(
                "{n} queued commands were not run. They are in the input box."
            )),
        }
    }

    /// What the status line says about a command that waits for the turn.
    pub(crate) fn deferred_status(&self, input: &str) -> String {
        let name = input.split_whitespace().next().unwrap_or(input);
        format!("{name} queued \u{2014} runs when the current turn finishes\u{2026}")
    }

    /// The timing options, as a plain copy. They were read from the options
    /// when the UI config loaded: the lock guards a few numbers and no Lua
    /// runs here.
    pub(crate) fn timing(&self) -> crate::lua::UiTiming {
        self.lua
            .registries
            .options
            .lock()
            .map(|options| options.timing)
            .unwrap_or_default()
    }

    /// The spinner clock's current frame, the one every spinner shows. Read
    /// per frame and per tick; the lock guards plain data and no Lua runs.
    pub(crate) fn spinner_frame(&self) -> String {
        self.lua
            .registries
            .options
            .lock()
            .map(|options| options.spinner.frame().to_string())
            .unwrap_or_default()
    }

    /// The spinner interval, for the tick that advances the frame.
    pub(crate) fn spinner_interval(&self) -> std::time::Duration {
        self.lua
            .registries
            .options
            .lock()
            .map(|options| options.spinner.interval())
            .unwrap_or_default()
    }

    /// Is the streaming cursor currently being rendered? Drives the
    /// blink wake-up so the cursor toggles even when no model deltas
    /// are arriving to redraw the screen on their own.
    pub(crate) fn is_cursor_visible(&self) -> bool {
        !self.snapshot.transcript.streaming.text.is_empty()
            || !self.snapshot.transcript.streaming.thinking.is_empty()
            || !self.snapshot.transcript.streaming.tool_uses.is_empty()
            || self.snapshot.transcript.streaming.waiting
            || self.surface.waiting_since.is_some()
    }

    /// Wall-clock blink phase: cursor on for one blink period, off for the
    /// next (`rb.opt.ui.timing.cursor_blink_ms`, 500 by default). Always on
    /// when the blink is off. Anchored to `start_instant` so all panels in a
    /// frame agree.
    pub(crate) fn cursor_on(&self) -> bool {
        let Some(period) = self.timing().cursor_blink else {
            return true;
        };
        let ms = self.start_instant.elapsed().as_millis() as u64;
        (ms / (period.as_millis() as u64).max(1)).is_multiple_of(2)
    }
}
