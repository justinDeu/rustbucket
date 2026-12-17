//! Closing, listing, renaming, deleting and exporting sessions, and the
//! save at shutdown.

use crate::turns::TurnSlot;
use crate::{Engine, SessionRuntime};
use anyhow::{Result, anyhow};
use rb_agent::host::SessionHandle;
use rb_agent::session::index::SessionFilter;
use rb_ipc::{ServerEvent, SessionSummary};
use rb_schema::hook::{SessionDeleteReason, SessionEndCtx, SessionEndReason};
use rb_schema::session::ExportFormat;
use std::sync::Arc;

/// How long a close waits for the session's cancelled turn to stop.
const TURN_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

impl Engine {
    /// Persist every in-flight session to disk, after telling the hooks the
    /// sessions end. Called on daemon shutdown so messages added since the
    /// last incremental save are not lost. Errors are logged but do not abort
    /// the remaining saves.
    pub async fn save_all_sessions(&self) {
        let runtimes: Vec<(String, Arc<SessionRuntime>)> = self
            .sessions
            .runtimes()
            .await
            .iter()
            .map(|(id, runtime)| (id.clone(), runtime.clone()))
            .collect();
        for (session_id, runtime) in runtimes {
            runtime
                .hooks
                .session_end(&SessionEndCtx {
                    session_id,
                    reason: SessionEndReason::Shutdown,
                })
                .await;
            runtime.hooks.settle().await;
        }
        let handles: Vec<SessionHandle> = self.sessions.records().await.values().cloned().collect();
        for handle in handles {
            let session = handle.lock().await.clone();
            if let Err(e) = self.log.save(&session).await {
                tracing::error!(
                    session_id = %session.id,
                    error = %e,
                    "failed to save session on shutdown"
                );
            }
        }
        self.store.flush().await;
    }

    pub async fn close_session(&self, session_id: &str) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        // An open, an attach or a status that comes now waits for the end. A
        // close that finds one in progress waits for it too, and is done
        // with it: a second teardown would take down what came after.
        let Some(_closing) = self.sessions.begin_closing(session_id) else {
            self.wait_closed(session_id).await;
            return Ok(vec![]);
        };
        let was_open = self.get_session(session_id).await.is_some();
        // Nothing waiting starts a turn behind the close: the schedule
        // starts nothing in a session that closes.
        // A turn in flight stops, and ends the way a cancel ends it: its open
        // calls answered and its record saved, before the session lets go of
        // its log. The close then holds the turn slot to its end.
        let work = self.exit_work(session_id).await;
        let slot = self.stop_turn_for_close(session_id).await;
        if let Some(note) = work
            && slot.is_some()
            && let Some(handle) = self.get_session(session_id).await
        {
            let mut session = handle.lock().await;
            session.messages.push(note);
            if let Err(error) = self.log.save(&session).await {
                tracing::warn!(session_id, %error, "could not save work active at exit");
            }
        }
        // The handlers run before the session's runtime goes. They are given
        // the time to finish: a hook that archives the session is not cut off.
        if let Some(runtime) = self.get_runtime(session_id).await {
            runtime
                .hooks
                .session_end(&SessionEndCtx {
                    session_id: session_id.to_string(),
                    reason: SessionEndReason::Close,
                })
                .await;
            runtime.hooks.settle().await;
        }
        // A view of the session (a child's, watched from its parent) gets
        // what was sent to it before it learns the session is gone: the end
        // of observation closes its channel before the runtime, and with it
        // the lineage the view answers to, goes.
        if let Some(bus) = self.get_bus(session_id).await {
            bus.end_observation();
        }
        self.sessions.remove_record(session_id).await;
        self.sessions.remove_runtime(session_id).await;
        self.reload_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        // Drop the bus only after announcing the close, so any attached
        // clients see SessionClosed before their writers go silent.
        //
        // The bus fan-out reaches *every* attached client, including the
        // requester (whose connection is registered on the bus). We must
        // therefore NOT also return SessionClosed: the dispatcher pushes
        // returned events onto the requester's connection, which would
        // deliver a second, duplicate SessionClosed to that one client.
        // Rely solely on the bus broadcast so every client — requester
        // and observers alike — is notified exactly once.
        self.git_watches.stop(session_id);
        let closed_bus = self.sessions.remove_bus(session_id).await;
        if let Some(bus) = closed_bus {
            bus.send(ServerEvent::SessionClosed {
                session_id: session_id.to_string(),
            });
            bus.end_observation();
            if !bus.is_child() {
                self.announce_session_ended(session_id).await;
            }
        }
        self.forget_plugin_payloads(session_id);
        self.void_pending_approvals(session_id).await;
        self.forget_questions(session_id);
        self.served_changes.forget(session_id);
        self.providers.close_session(session_id).await;
        // The children this session started stop with it, foreground and
        // background, and their notices are no one's to read.
        self.spawns.close_session(session_id);
        // Its MCP servers stop with it, after the children that share them.
        self.close_mcp(session_id).await;
        // Monitors (issue #94) are keyed by monitor id but scoped to their
        // parent session. Cancel each timer — which SIGKILLs any in-flight
        // check's process group and lets the detached task exit — and drop
        // the entries so nothing is left running past close.
        self.teardown_session_monitors(session_id).await;
        // Background jobs die with the session: nothing may keep running for
        // a session nobody can see or ask about.
        self.teardown_session_jobs(session_id).await;
        // Nothing of this session writes its log now: let another process
        // take the session.
        self.store.release(session_id).await;
        // Teams (and their session-scoped mailboxes) are tied to the
        // session that created them. Remove the session's teams, then
        // drop the mailbox state for each removed team.
        let removed_team_ids = self
            .team_runtime
            .teams
            .write()
            .await
            .remove_for_session(session_id);
        if !removed_team_ids.is_empty() {
            let mut mailboxes = self.team_runtime.mailboxes.write().await;
            for team_id in &removed_team_ids {
                mailboxes.remove_team(team_id);
            }
        }
        if was_open {
            self.announce_session_closed(session_id);
        }
        // Last, so nothing the teardown queued for the session (the notice
        // of a child it stopped) stays behind it.
        self.forget_inbox(session_id);
        drop(slot);
        // SessionClosed is delivered via the bus broadcast above (which
        // reaches the requester too), so do not also return it here.
        Ok(vec![])
    }

    /// Cancel the turn that runs in `session_id`, as `CancelTurn` does, wait
    /// for it to free its slot, and take the slot for the close: no queued
    /// message, wake or command can start a turn the close would then tear
    /// down. A turn a wake slipped in meanwhile is cancelled too. The slot
    /// when the close holds it; `None` when a turn ignored the cancel past
    /// [`TURN_STOP_WAIT`], and the close goes on without it.
    async fn stop_turn_for_close(&self, session_id: &str) -> Option<TurnSlot> {
        let taken = async {
            loop {
                let bus = self.get_bus(session_id).await;
                {
                    let mut slots = self.turn_slots.lock();
                    match slots.token(session_id) {
                        None => {
                            if let Some(slot) = slots.claim_for_close(session_id) {
                                return slot;
                            }
                        }
                        Some(token) if !token.is_cancelled() => {
                            if let Some(bus) = &bus {
                                bus.send(ServerEvent::TurnCancelled {
                                    session_id: session_id.to_string(),
                                });
                            }
                            token.cancel();
                        }
                        Some(_) => {}
                    }
                }
                // The slot goes with an admitted operation, which wakes this.
                tokio::select! {
                    () = self.lifecycle.changed() => {}
                    () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                }
            }
        };
        let held = tokio::time::timeout(TURN_STOP_WAIT, taken).await.ok();
        if held.is_none() {
            tracing::warn!(
                session_id,
                "closing a session whose turn did not stop in time"
            );
        }
        held
    }

    /// The sessions a client may resume that `filter` keeps, newest first.
    pub async fn list_sessions(&self, filter: &SessionFilter) -> Result<Vec<SessionSummary>> {
        // Sessions store their canonical directory, so the client's path
        // (`..`, a symlink) is resolved the same way before it is compared.
        let filter = SessionFilter {
            directory: filter
                .directory
                .as_deref()
                .map(rb_agent::session::layout::canonical_dir),
            ..filter.clone()
        };
        let entries = self
            .store
            .search(&filter)
            .await?
            .into_iter()
            // Every launch makes an empty session. A user who named one
            // before sending a prompt can still return to it by name.
            .filter(|entry| {
                entry.parent_id.is_none() && (entry.message_count > 0 || entry.title.is_some())
            });
        let mut summaries = Vec::new();
        for entry in entries {
            summaries.push(SessionSummary {
                clients: self.session_clients(&entry.id).await,
                id: entry.id,
                created_at: entry.created_at,
                updated_at: entry.updated_at,
                provider_name: entry.provider_name,
                model_name: entry.model_name,
                working_dir: entry.working_dir,
                message_count: entry.message_count,
                title: entry.title,
                first_prompt: entry.first_prompt,
                preview: entry.preview,
                parent_id: entry.parent_id,
                forked_from: entry.forked_from,
                copied_turns: entry.copied_turns,
                checkout: entry.checkout,
            });
        }
        Ok(summaries)
    }

    pub async fn rename_session(&self, session_id: &str, title: &str) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        anyhow::ensure!(
            uuid::Uuid::try_parse(title.trim()).is_err(),
            "UUIDs are reserved for session IDs. Choose another name"
        );
        let title = self.store.rename(session_id, title).await?;
        Ok(vec![ServerEvent::SessionRenamed {
            session_id: session_id.to_string(),
            title,
        }])
    }

    /// Delete a session from disk, and the sessions it spawned. Each one that
    /// is open is closed first: closing stops its monitors, which would
    /// otherwise save the session again behind the delete. Refused while a
    /// turn runs in any of them, since the turn would save into a log that
    /// no longer exists, and while a spawned child's run gate is claimed,
    /// since an apply or a discard of the child's isolated copy reads and
    /// stages that copy until it ends.
    pub async fn delete_session(&self, session_id: &str) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        if !rb_agent::session::store::is_valid_id(session_id) {
            return Err(anyhow!("invalid session id: {session_id:?}"));
        }
        let mut family = self.store.descendants(session_id).await?;
        family.push(session_id.to_string());
        {
            if family.iter().any(|id| self.turn_slots.is_held(id)) {
                return Err(anyhow!(
                    "a turn is running in that session or one it spawned. \
                     Cancel it before deleting the session."
                ));
            }
        }
        if let Some(id) = family.iter().find(|id| self.spawns.run_gate_claimed(id)) {
            let agent = self
                .spawns
                .view(id)
                .map_or_else(|| "a spawn".to_string(), |run| run.agent);
            return Err(anyhow!(
                "\"{agent}\" ({id}) is running, being resumed, or applying or discarding \
                 the changes of a spawned session. Wait for that to end, then delete \
                 the session again."
            ));
        }
        for id in &family {
            if self.get_session(id).await.is_some() {
                self.close_session(id).await?;
            }
            // The session's snapshot ref drops with its files, so the
            // workspace's shadow repo collects its trees. Children never
            // snapshotted; a peek that finds nothing is fine.
            self.drop_snapshot_ref(id).await;
            // An isolated child's workspace copy goes with its session: the
            // unapplied changes it holds were the deleted child's to give.
            // Under the copy's root lock, last of the locks the removal
            // needs, in the order an apply takes them: the removal reads
            // the marker and takes the copy away beside a spawn's or an
            // apply's use of the same tree.
            let worktree_lock = self
                .read_worktree_marker(id)
                .map(|marker| self.worktree_locks.lock_of(&marker.root_session_id));
            let worktree_guard = match &worktree_lock {
                Some(lock) => Some(lock.lock().await),
                None => None,
            };
            self.remove_child_worktree(id).await;
            drop(worktree_guard);
            drop(worktree_lock);
            // The session's directory holds its log, tool output and plan.
            self.store.delete(id).await.or_else(|e| {
                // A child with no log of its own was never saved. Only the
                // session that was asked for has to exist.
                if id == session_id { Err(e) } else { Ok(()) }
            })?;
            self.announce_session_deleted(id, SessionDeleteReason::User);
        }
        Ok(vec![ServerEvent::SessionDeleted {
            session_id: session_id.to_string(),
        }])
    }

    /// Write a session's transcript as Markdown or JSON lines. Reads the
    /// saved log, which a turn in progress does not hold, so an export does
    /// not wait for it.
    pub async fn export_session(
        &self,
        session_id: &str,
        path: Option<&str>,
        format: ExportFormat,
    ) -> Result<Vec<ServerEvent>> {
        let record = self.store.peek(session_id).await?;
        let text = match format {
            ExportFormat::Jsonl => rb_agent::session::export::to_jsonl(&record),
            // Lua renders the Markdown, on a thread that may block.
            ExportFormat::Markdown => {
                let bundled = self.bundled_plugins.clone();
                let config_dir = self.paths.config_dir.clone();
                let record = record.clone();
                tokio::task::spawn_blocking(move || {
                    crate::export::render_markdown(&bundled, Some(&config_dir), &record)
                })
                .await??
            }
        };
        let written = rb_agent::session::export::write_export(
            &record,
            format,
            &self.paths.exports_dir,
            path,
            &text,
        )
        .await?;
        Ok(vec![ServerEvent::SessionExported {
            session_id: session_id.to_string(),
            path: written.to_string_lossy().into_owned(),
        }])
    }
}

impl Engine {
    pub async fn export_diagram(
        &self,
        session_id: &str,
        message_id: &str,
        index: usize,
        path: &str,
    ) -> Result<Vec<ServerEvent>> {
        use rb_schema::transcript::ContentBlock;
        use std::path::PathBuf;
        let record = self.store.peek(session_id).await?;
        let message = record
            .messages
            .iter()
            .find(|msg| msg.id == message_id)
            .ok_or_else(|| anyhow!("Diagram message unavailable"))?;
        let text = message
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let base = record
            .working_dir
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.paths.exports_dir.clone());
        let dest = match path.strip_prefix("~/") {
            Some(tail) => PathBuf::from(
                std::env::var_os("HOME").ok_or_else(|| anyhow!("Missing home directory"))?,
            )
            .join(tail),
            None => base.join(path),
        };
        let path = tokio::task::spawn_blocking(move || -> Result<String> {
            use std::io::Write;
            let (lang, source) = rb_diagrams::fences(&text)
                .into_iter()
                .nth(index)
                .ok_or_else(|| anyhow!("Diagram unavailable"))?;
            let format = dest
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            anyhow::ensure!(
                matches!(
                    format.as_str(),
                    "svg" | "png" | "jpg" | "jpeg" | "mmd" | "excalidraw"
                ),
                "Expected .svg, .png, .jpg, .mmd or .excalidraw"
            );
            let bytes = rb_diagrams::convert(&lang, &source, &format)?;
            let mut file = std::fs::File::create_new(&dest)
                .map_err(|e| anyhow!("Cannot create {}: {e}", dest.display()))?;
            file.write_all(&bytes)?;
            Ok(dest.display().to_string())
        })
        .await??;
        Ok(vec![ServerEvent::PluginNotice {
            session_id: Some(session_id.to_owned()),
            source: "diagrams".into(),
            title: Some("Diagram exported".into()),
            text: path,
            level: Default::default(),
            desktop: false,
        }])
    }
}
