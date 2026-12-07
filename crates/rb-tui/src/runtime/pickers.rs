use super::*;

impl TuiRuntime {
    /// Stop watching `previous` after the client moved to another session.
    /// The connection stays attached to a session until it says otherwise.
    /// Its background jobs keep running: they stop with the session, with the
    /// daemon, or when no client is connected at all.
    pub(crate) async fn leave_session(&mut self, previous: Option<String>) -> Result<()> {
        if let Some(session_id) = previous {
            self.client
                .send(ClientRequest::DetachSession { session_id })
                .await?;
        }
        Ok(())
    }

    /// What follows a switch to a session the daemon opened, however the
    /// switch was noticed: the old session detaches, and the view starts clean
    /// for the new one. `switched` is false when the session on show was
    /// resumed again, which keeps its queue.
    pub(crate) async fn complete_switch(
        &mut self,
        previous: Option<String>,
        switched: bool,
    ) -> Result<()> {
        self.surface.abandoned_open = None;
        self.leave_session(previous).await?;
        if switched {
            // The launch's unlock covered the session left, not this one.
            self.unlock = false;
            self.launch_wait = LaunchWait::None;
            self.surface.parent_approval_ids.clear();
            self.surface.staged_approvals.clear();
        }
        self.sync_ui_plugins()?;
        if switched {
            self.return_queue_to_input();
        } else {
            self.surface.input.text.clear();
            self.surface.input.cursor = 0;
        }
        self.surface.scroll_offsets.clear();
        self.surface.modal_stack.clear();
        // The pickers go, and their ids go with them: the callbacks they
        // parked stay in the VM the switch keeps, so a fixed id ("model",
        // "file") that stayed parked would refuse every later open.
        for picker in &self.lua_ui.overlays {
            self.lua.forget_overlay(&picker.spec.id);
        }
        self.lua_ui.overlays.clear();
        self.render_cache = PanelRenderCache::new();
        if switched {
            self.surface.mode = "insert".to_string();
        }
        Ok(())
    }

    /// Open a fresh session without restarting the process.
    pub(crate) async fn open_new_session(&mut self) -> Result<()> {
        // The new session starts on the model this one runs on. With none
        // known there is nothing to keep, and a guess would start the
        // session on a provider the user may not have.
        let (Some(provider), Some(model)) = (
            self.snapshot.provider.current.clone(),
            self.snapshot.model.current.clone(),
        ) else {
            self.notice("No model is selected yet. Pick one with /model, then run /new.");
            return Ok(());
        };
        let cwd = self.snapshot.working_dir.clone().unwrap_or_else(|| {
            std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string())
        });

        let previous = self.snapshot.session_id.clone();
        self.mode_list_requested = None;
        // A new session is not what `--resume --dangerous` was for.
        self.launch_wait = LaunchWait::None;
        self.client
            .send(ClientRequest::OpenSession {
                resume: None,
                provider,
                model,
                cwd,
                add_dirs: Vec::new(),
                plugin_dirs: self.plugin_dirs.clone(),
                trust_workspace: false,
                grants: Vec::new(),
                session_id: None,
                selection_override: None,
                self_dev: false,
                dangerous: false,
                unlock: false,
            })
            .await?;

        // Wait for the new session's SessionOpened. The view already shows a
        // session, so an event of that one (a `TurnReady`, say) must not end
        // the wait: only an open with another id does. An `Error` ends it too,
        // the daemon having refused the open. An error has no request id, so
        // it may be another's: `abandoned_open` makes the real
        // `SessionOpened`, if it comes, detach the session this one left.
        loop {
            let Some(event) = self.client.next_event().await else {
                return Err(anyhow!("daemon disconnected during new session"));
            };
            let done = match &event {
                ServerEvent::SessionOpened { session_id, .. } => {
                    (Some(session_id) != previous.as_ref()).then_some(true)
                }
                ServerEvent::Error { .. } => Some(false),
                _ => None,
            };
            let _ = reduce_server_event(&mut self.snapshot, &mut self.diagnostics, event);
            match done {
                Some(true) => break,
                Some(false) => {
                    self.surface.waiting_since = None;
                    self.surface.abandoned_open = previous;
                    return Ok(());
                }
                None => {}
            }
        }
        self.complete_switch(previous, true).await?;

        Ok(())
    }

    /// Open the saved session `session_id` in this client, leaving the one
    /// shown. A refusal stays in the transcript and the view keeps its
    /// session.
    pub(crate) async fn resume_session(&mut self, session_id: String) -> Result<LoopControl> {
        // Only a session picked from the startup picker is the launch's.
        let launch = std::mem::take(&mut self.launch_wait) == LaunchWait::Picked;
        self.switch_session(session_id, launch).await?;
        Ok(LoopControl::Continue)
    }

    /// [`resume_session`](Self::resume_session), and whether the session
    /// opened. Waits for `SessionOpened`, which resets the view, or for the
    /// daemon's refusal. A caller that goes on in the new session, such as a
    /// plan handoff, checks the answer.
    pub(crate) async fn switch_session(
        &mut self,
        session_id: String,
        launch: bool,
    ) -> Result<bool> {
        let provider = self
            .snapshot
            .provider
            .current
            .clone()
            .unwrap_or_else(|| "anthropic".to_string());
        let model = self
            .snapshot
            .model
            .current
            .clone()
            .unwrap_or_else(|| "claude-sonnet-4-5".to_string());
        let cwd = self.snapshot.working_dir.clone().unwrap_or_else(|| {
            std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string())
        });

        // Resuming the session already shown keeps its attachment.
        let previous = self
            .snapshot
            .session_id
            .clone()
            .filter(|current| *current != session_id);
        self.mode_list_requested = None;
        // `launch`: the session was picked from the startup picker of
        // `--resume --dangerous`, so it starts in the mode.
        // Opening the session on screen again is the same launch.
        let same_session = self.snapshot.session_id.as_deref() == Some(session_id.as_str());
        self.client
            .send(ClientRequest::OpenSession {
                resume: Some(session_id.clone()),
                provider,
                model,
                cwd,
                add_dirs: Vec::new(),
                plugin_dirs: self.plugin_dirs.clone(),
                trust_workspace: false,
                grants: Vec::new(),
                session_id: None,
                selection_override: None,
                self_dev: false,
                dangerous: launch,
                unlock: self.unlock && same_session,
            })
            .await?;

        // The view already shows a session, so an event of it, such as the
        // `TurnReady` that ends the turn which started this switch, must not
        // end the wait. The daemon answers a failed open with an `Error` and
        // nothing else, so that ends it too.
        let opened = loop {
            let Some(event) = self.client.next_event().await else {
                return Err(anyhow!("daemon disconnected during session resume"));
            };
            let done = match &event {
                ServerEvent::SessionOpened { session_id: id, .. } => {
                    (*id == session_id).then_some(true)
                }
                ServerEvent::Error { .. } => Some(false),
                _ => None,
            };
            let _ = reduce_server_event(&mut self.snapshot, &mut self.diagnostics, event);
            if let Some(opened) = done {
                break opened;
            }
        };
        if !opened {
            self.surface.waiting_since = None;
            self.surface.abandoned_open = previous;
            return Ok(false);
        }
        let switched = previous.is_some();
        self.complete_switch(previous, switched).await?;
        if launch {
            self.unlock = true;
        }

        Ok(true)
    }
}
