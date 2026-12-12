//! File snapshots around a session's turns: the call before a user turn
//! and the one at its end, the file restore of a rewind, and the file
//! counts the turn picker shows. The shadow git repositories themselves are
//! [`rb_tools::snapshots`]; this is where the engine decides when a
//! snapshot is taken and what a rewind does with one.

use crate::Engine;
use rb_ipc::{CodeRestore, ServerEvent, SkippedPath};
use rb_schema::transcript::TranscriptMessage;
use std::path::Path;

impl Engine {
    /// The session's snapshot settings: its config's `rb.opt.snapshots`
    /// patch over the host's baseline. A session with no runtime (it never
    /// opened, or it closed) keeps the baseline.
    pub(crate) async fn snapshot_config(
        &self,
        session_id: &str,
    ) -> rb_schema::config::SnapshotsOptions {
        let fallback = self.settings.read(|s| s.snapshots.clone()).await;
        match self.get_runtime(session_id).await {
            Some(runtime) => runtime.host.configured_snapshots(fallback),
            None => fallback,
        }
    }

    /// Take one snapshot of the session's workspace. Called right before a
    /// user turn starts, keyed by the user message the turn answers, and
    /// once more when a turn ends, unkeyed. The store runs on its own task:
    /// its poll chain of git calls, stacked on the turn's, is deeper than a
    /// worker thread's stack. A workspace the store refused is said so in
    /// the transcript once; a git failure is a warning, and the next turn
    /// tries again.
    pub(crate) async fn snapshot_workspace(
        &self,
        session_id: &str,
        workspace: &Path,
        config: &rb_schema::config::SnapshotsOptions,
        key: Option<&str>,
    ) {
        if !config.enabled {
            return;
        }
        let options = rb_tools::snapshots::SnapshotOptions {
            exclude: config.exclude.clone(),
            max_files: config.max_files,
            max_bytes: config.max_bytes,
        };
        let store = self.snapshots.clone();
        let session_id = session_id.to_string();
        let workspace = workspace.to_path_buf();
        let key = key.map(str::to_string);
        let taken = tokio::spawn({
            let session_id = session_id.clone();
            async move {
                store
                    .snapshot(&session_id, &workspace, &options, key.as_deref())
                    .await
            }
        })
        .await;
        let taken = match taken {
            Ok(taken) => taken,
            Err(e) => rb_tools::snapshots::SnapshotStatus::Failed {
                reason: format!("the snapshot task: {e}"),
            },
        };
        match taken {
            rb_tools::snapshots::SnapshotStatus::Taken { .. } => {}
            rb_tools::snapshots::SnapshotStatus::Failed { reason } => {
                tracing::warn!(session_id, reason = %reason, "file snapshot failed");
            }
            rb_tools::snapshots::SnapshotStatus::Refused { reason } => {
                if !self.snapshots.told_refusal(&session_id) {
                    self.append_snapshot_notice(
                        &session_id,
                        format!(
                            "file snapshots of this workspace stopped ({reason}), so \
                             rewinds of the turns after that cannot restore files. \
                             rb.opt.snapshots has the limits."
                        ),
                    )
                    .await;
                }
            }
        }
    }

    /// The end-of-turn snapshot: the last thing a turn does before the
    /// session's slot frees, so the next turn's pre-turn snapshot can never
    /// land in the chain ahead of it.
    pub(crate) async fn snapshot_turn_end(&self, session_id: &str) {
        let config = self.snapshot_config(session_id).await;
        if !config.enabled {
            return;
        }
        let Some(workspace) = self.snapshot_workspace_of(session_id).await else {
            return;
        };
        self.snapshot_workspace(session_id, &workspace, &config, None)
            .await;
    }

    /// The session's working directory, which a resume keeps.
    pub(crate) async fn snapshot_workspace_of(
        &self,
        session_id: &str,
    ) -> Option<std::path::PathBuf> {
        let working_dir = match self.get_session(session_id).await {
            Some(handle) => handle.lock().await.working_dir.clone(),
            None => self.store.peek(session_id).await.ok()?.working_dir,
        };
        Some(std::path::PathBuf::from(working_dir?))
    }

    /// Append a display-only system notice about snapshots to the
    /// transcript and broadcast it. Called outside the turn's session lock
    /// or between turns, so taking the lock is safe.
    async fn append_snapshot_notice(&self, session_id: &str, text: String) {
        let Some(handle) = self.get_session(session_id).await else {
            return;
        };
        let message = TranscriptMessage::system_text(text);
        {
            let mut sess = handle.lock().await;
            sess.messages.push(message.clone());
            sess.touch();
            let _ = self.log.save(&sess).await;
            if let Some(runtime) = self.get_runtime(session_id).await {
                rb_agent::hooks::notify_added(runtime.hooks.as_ref(), &sess, &message).await;
            }
        }
        if let Some(bus) = self.get_bus(session_id).await {
            bus.send(ServerEvent::MessageAdded { message });
        }
    }

    /// The session's user turns with how many workspace files changed
    /// after each. A session whose workspace has no snapshots shows zero.
    /// `Some(reason)` comes back when the store refuses the workspace's
    /// new snapshots: the chain that exists still fills the counts (a
    /// rewind of the turns before the refusal restores their files), and
    /// the picker says why the later ones show zero.
    pub(crate) async fn turn_file_counts(
        &self,
        session_id: &str,
        workspace: Option<&Path>,
        turns: &mut [rb_schema::ipc::TurnInfo],
    ) -> Option<String> {
        let workspace = workspace?;
        match self.snapshots.chain_state(session_id, workspace).await {
            rb_tools::snapshots::ChainState::Chain(chain) => {
                let mut snapshots = std::collections::HashMap::new();
                // The chain is newest first. Keep that snapshot when a
                // retry recorded the same key more than once.
                for entry in chain {
                    snapshots
                        .entry(entry.subject)
                        .or_insert((entry.files_changed, entry.paths));
                }
                for turn in turns.iter_mut() {
                    if let Some((count, paths)) = snapshots.remove(&turn.message_id) {
                        turn.files_changed = count;
                        turn.snapshot_paths = Some(paths);
                    }
                }
            }
            rb_tools::snapshots::ChainState::Empty => {}
        }
        let options = self.snapshot_options(session_id).await;
        self.snapshots.refusal_of(workspace, &options)
    }

    /// The session's snapshot options, as the store wants them.
    pub(crate) async fn snapshot_options(
        &self,
        session_id: &str,
    ) -> rb_tools::snapshots::SnapshotOptions {
        let config = self.snapshot_config(session_id).await;
        rb_tools::snapshots::SnapshotOptions {
            exclude: config.exclude,
            max_files: config.max_files,
            max_bytes: config.max_bytes,
        }
    }

    /// Put the files of the snapshot taken before `message_id`'s turn back,
    /// as the `restore` mode of a rewind asked. `Ok(None)` when nothing was
    /// restorable, with why; the caller decides what becomes of the
    /// conversation cut.
    pub(crate) async fn restore_workspace(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> (Option<CodeRestore>, Option<String>) {
        let config = self.snapshot_config(session_id).await;
        if !config.enabled {
            return (None, Some("file snapshots are off for this session".into()));
        }
        let Some(workspace) = self.snapshot_workspace_of(session_id).await else {
            return (
                None,
                Some("the session has no working directory to restore".into()),
            );
        };
        let options = rb_tools::snapshots::SnapshotOptions {
            exclude: config.exclude.clone(),
            max_files: config.max_files,
            max_bytes: config.max_bytes,
        };
        // The store runs on its own task, as a snapshot's does: a rewind's
        // poll chain plus the restore's git calls would not fit a worker
        // thread's stack.
        let store = self.snapshots.clone();
        let session_id = session_id.to_string();
        let message_id = message_id.to_string();
        let outcome = tokio::spawn(async move {
            store
                .restore(&session_id, &workspace, &options, &message_id)
                .await
        })
        .await;
        restore_outcome(outcome)
    }

    /// Put the workspace files back the way they were right before the
    /// last code restore, for `/redo`. Nothing is cut from the transcript.
    pub(crate) async fn redo_workspace(
        &self,
        session_id: &str,
    ) -> (Option<CodeRestore>, Option<String>) {
        let config = self.snapshot_config(session_id).await;
        if !config.enabled {
            return (None, Some("file snapshots are off for this session".into()));
        }
        let Some(workspace) = self.snapshot_workspace_of(session_id).await else {
            return (
                None,
                Some("the session has no working directory to restore".into()),
            );
        };
        let options = rb_tools::snapshots::SnapshotOptions {
            exclude: config.exclude.clone(),
            max_files: config.max_files,
            max_bytes: config.max_bytes,
        };
        let store = self.snapshots.clone();
        let session_id = session_id.to_string();
        let outcome =
            tokio::spawn(async move { store.redo(&session_id, &workspace, &options).await }).await;
        restore_outcome(outcome)
    }

    /// Drop the session's snapshot ref, so its trees go at the next
    /// collection. Called when the session is deleted; the session's own
    /// files are gone by then, so the workspace is read first.
    pub(crate) async fn drop_snapshot_ref(&self, session_id: &str) {
        if let Some(workspace) = self.snapshot_workspace_of(session_id).await {
            self.snapshots.drop_session(&workspace, session_id).await;
        }
    }
}

/// What a restore task answered, as the engine's callers want it: the
/// report as a `CodeRestore`, or why nothing came back.
fn restore_outcome(
    outcome: Result<rb_tools::snapshots::RestoreOutcome, tokio::task::JoinError>,
) -> (Option<CodeRestore>, Option<String>) {
    let outcome = outcome.unwrap_or_else(|e| {
        rb_tools::snapshots::RestoreOutcome::Unavailable(format!("the restore task: {e}"))
    });
    match outcome {
        rb_tools::snapshots::RestoreOutcome::Restored(report) => {
            let code = CodeRestore {
                restored: report.restored,
                removed: report.removed,
                skipped: report
                    .skipped
                    .into_iter()
                    .map(|(path, reason)| SkippedPath { path, reason })
                    .collect(),
            };
            (Some(code), None)
        }
        rb_tools::snapshots::RestoreOutcome::Unavailable(reason) => (None, Some(reason)),
    }
}
