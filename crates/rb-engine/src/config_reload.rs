//! Reloading config across the daemon: one `/reload` brings the daemon VM and
//! every session to the files on disk, without a second process.
//!
//! A session's `/reload` reloads the daemon VM, then the session's VM, and
//! replies. After the reply, every other session whose config fingerprint
//! (`SessionRuntime::config_hash`) no longer matches its files is marked. A
//! marked session reloads at a turn boundary: at once when it is idle, and
//! otherwise before its next turn does any work (`TurnRunner::run`), or when
//! its current turn has ended. A session never reloads mid-turn.

use crate::*;
use std::sync::Arc;

/// A session marked to reload at its next turn boundary.
#[derive(Clone, Debug)]
pub(crate) struct PendingReload {
    /// The fingerprint the session's VM was built from.
    pub(crate) built_from: String,
    /// A saved setting asked for it, not a `/reload`: the session tells its
    /// clients the mode it runs in, with no "config reloaded" notice, and
    /// its MCP servers keep running.
    pub(crate) quiet: bool,
}

impl From<String> for PendingReload {
    fn from(built_from: String) -> Self {
        Self {
            built_from,
            quiet: false,
        }
    }
}

/// The notice a reloaded session shows in its transcript.
pub(crate) const RELOADED_NOTICE: &str = "config reloaded";

fn system_event(text: impl Into<String>) -> ServerEvent {
    ServerEvent::MessageAdded {
        message: TranscriptMessage::system_text(text),
    }
}

impl Engine {
    /// The fingerprint of the files the daemon VM was built from.
    pub fn daemon_config_hash(&self) -> String {
        self.daemon_vm().config_hash().to_string()
    }

    /// Whether config work may start: not while the daemon shuts down or
    /// hands off to a new binary.
    fn config_work_allowed(&self) -> bool {
        self.admit_operation().is_ok()
            && !self
                .lifecycle
                .boundary_stop
                .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Reload `session_id` with `announce`, serialized with every other
    /// reload. Lock order is always the session's turn slot, then
    /// `config_reload`, and `config_reload` never waits on a session lock: a
    /// session in a turn would otherwise hold every reload up. A busy session
    /// is marked and reloads when its turn ends, and `None` says so.
    pub(crate) async fn reload_session_serialized(
        self: &Arc<Self>,
        session_id: &str,
        announce: bool,
    ) -> Result<Option<Vec<ServerEvent>>> {
        let runner = crate::TurnRunner::new(self.clone());
        let slot = match runner.claim_checked(session_id).await {
            Ok(Some(slot)) => slot,
            Ok(None) => {
                self.mark_pending(session_id, false).await;
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let events = {
            let _serial = self.config_reload.lock().await;
            self.reload_session(session_id, announce).await
        };
        slot.release();
        events.map(Some)
    }

    /// Mark `session_id` to reload at its next turn boundary, whatever its
    /// files say. `quiet` for a saved setting: a `/reload` mark already
    /// there stays one.
    pub(crate) async fn mark_pending(&self, session_id: &str, quiet: bool) {
        if let Some(runtime) = self.get_runtime(session_id).await {
            let mut pending = self
                .reload_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let quiet = quiet && pending.get(session_id).is_none_or(|mark| mark.quiet);
            pending.insert(
                session_id.to_string(),
                PendingReload {
                    built_from: runtime.config_hash.clone(),
                    quiet,
                },
            );
        }
    }

    /// `/reload` in `session_id`: the daemon VM first, then this session's VM.
    /// The other sessions follow after the reply. A session in a turn does not
    /// reload mid-turn: it is marked and says so.
    pub async fn reload_config(self: &Arc<Self>, session_id: &str) -> Result<Vec<ServerEvent>> {
        if self.get_runtime(session_id).await.is_none() {
            return Err(anyhow!("unknown session"));
        }
        let mut events = Vec::new();
        {
            let _serial = self.config_reload.lock().await;
            match self.reload_daemon_scripts().await {
                Ok(daemon) => events.extend(daemon),
                Err(error) => {
                    tracing::warn!(%error, "the daemon scripts could not reload");
                    events.push(system_event(format!(
                        "the daemon scripts could not reload: {error:#}"
                    )));
                }
            }
        }
        let own = self.reload_session_serialized(session_id, true).await;
        // The others follow whether or not this session's own reload worked.
        self.spawn_follow(Some(session_id.to_string()));
        match own? {
            Some(session) => events.extend(session),
            None => events.push(system_event(
                "a turn is running: this session reloads when the turn ends",
            )),
        }
        Ok(events)
    }

    /// `rustbucket server reload`: the daemon VM, and every session that is stale.
    pub async fn reload_all_config(self: &Arc<Self>) -> Result<Vec<ServerEvent>> {
        let events = {
            let _serial = self.config_reload.lock().await;
            self.reload_daemon_scripts().await
        };
        self.spawn_follow(None);
        events
    }

    /// [`Engine::follow_reload`] in a task of its own, so a reply does not
    /// wait for as many sessions as the daemon serves.
    pub(crate) fn spawn_follow(self: &Arc<Self>, except: Option<String>) {
        let engine = crate::engine_ref::WeakEngine::new(self);
        tokio::spawn(async move {
            if let Some(engine) = engine.upgrade() {
                engine.follow_reload(except.as_deref()).await;
            }
        });
    }

    /// Mark every top-level session but `except` whose files changed since
    /// its VM was built, and reload the ones that are between turns.
    pub(crate) async fn follow_reload(self: &Arc<Self>, except: Option<&str>) {
        if !self.config_work_allowed() {
            return;
        }
        let ids: Vec<String> = self
            .sessions
            .runtimes()
            .await
            .iter()
            .filter(|(id, runtime)| runtime.depth == 0 && Some(id.as_str()) != except)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(built_from) = self.stale_since(&id).await {
                self.reload_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.clone(), built_from.clone().into());
                // It may have reloaded while its files were being hashed: a
                // mark left behind would only wait for its next turn.
                if self
                    .get_runtime(&id)
                    .await
                    .is_none_or(|runtime| runtime.config_hash != built_from)
                {
                    self.reload_pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    continue;
                }
                self.apply_pending_reload(&id).await;
            }
        }
    }

    /// The fingerprint `session_id`'s VM was built from, when the files now
    /// hash differently.
    pub(crate) async fn stale_since(&self, session_id: &str) -> Option<String> {
        let runtime = self.get_runtime(session_id).await?;
        let cwd = std::path::PathBuf::from(runtime.working_dir.as_deref()?);
        if runtime.config_hash.is_empty() {
            return None;
        }
        let resolved = self.resolve_session_plugins(
            &cwd,
            runtime.plugins.dirs.clone(),
            runtime.plugins.run.clone(),
        );
        let files = self.files_hash(&cwd, &resolved).await;
        let now =
            Self::config_hash_of(files, resolved.set.infos(), runtime.plugins.set.infos()).await;
        (now != runtime.config_hash).then(|| runtime.config_hash.clone())
    }

    /// Reload `session_id` if it is marked and between turns. A busy session
    /// stays marked: its next turn reloads it before any work, and the end of
    /// the current one looks again.
    pub(crate) async fn apply_pending_reload(self: &Arc<Self>, session_id: &str) {
        if !self.is_reload_pending(session_id) || !self.config_work_allowed() {
            return;
        }
        // A turn paused for an approval is still a turn.
        if self.session_awaiting_approval(session_id).await {
            return;
        }
        let runner = crate::TurnRunner::new(self.clone());
        // Holding the slot keeps a new turn from starting mid-reload.
        let Ok(Some(slot)) = runner.claim_checked(session_id).await else {
            return;
        };
        self.reload_held(session_id).await;
        slot.release();
    }

    /// [`Engine::apply_pending_reload`] in a task, for the end of a turn: the
    /// turn's `TurnReady` goes out first.
    pub(crate) fn spawn_apply_pending(self: &Arc<Self>, session_id: String) {
        if !self.is_reload_pending(&session_id) {
            return;
        }
        let engine = crate::engine_ref::WeakEngine::new(self);
        tokio::spawn(async move {
            if let Some(engine) = engine.upgrade() {
                engine.apply_pending_reload(&session_id).await;
            }
        });
    }

    pub(crate) fn is_reload_pending(&self, session_id: &str) -> bool {
        self.reload_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(session_id)
    }

    /// Reload `session_id` now if it is marked. The caller holds the
    /// session's turn slot, so no turn runs meanwhile.
    pub(crate) async fn reload_held(self: &Arc<Self>, session_id: &str) {
        if !self.is_reload_pending(session_id) {
            return;
        }
        // Not while the daemon shuts down: the mark stays.
        let Ok(_operation) = self.admit_operation() else {
            return;
        };
        let Some(PendingReload { built_from, quiet }) = self
            .reload_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
        else {
            return;
        };
        let _serial = self.config_reload.lock().await;
        let Some(runtime) = self.get_runtime(session_id).await else {
            return;
        };
        // Reloaded since it was marked, by its own `/reload` or by a turn.
        if runtime.config_hash != built_from {
            return;
        }
        let reloaded = if quiet {
            let cwd = runtime.working_dir.clone();
            self.rebuild_runtime(session_id, cwd.as_deref(), true)
                .await
                .map(|rebuilt| rebuilt.quiet_events(session_id))
        } else {
            self.reload_session(session_id, true).await
        };
        let events = match reloaded {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(session_id, %error, "the session could not follow the reload");
                vec![system_event(format!("config reload failed: {error:#}"))]
            }
        };
        if let Some(bus) = self.sessions.bus(session_id).await {
            for event in events {
                bus.send(event);
            }
        }
    }
}
