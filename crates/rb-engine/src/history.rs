//! Rewind and fork: cutting a session back to an earlier user turn, and
//! copying it into a new session. The record logic is in
//! `rb_agent::session::rewind`. This is what the daemon adds: who may ask,
//! when, and what has to change around the record.

use crate::{Engine, TurnRunner};
use anyhow::{Result, anyhow};
use rb_agent::host::SessionHandle;
use rb_agent::session::SessionRecord;
use rb_agent::session::rewind;
use rb_ipc::{BranchRelation, HistoryBranch, HistoryOp, HistoryRefusal, ServerEvent, TurnInfo};
use std::sync::Arc;

fn refused(
    session_id: &str,
    op: HistoryOp,
    reason: HistoryRefusal,
    message: &str,
) -> Vec<ServerEvent> {
    vec![ServerEvent::HistoryRefused {
        session_id: session_id.to_string(),
        op,
        reason,
        message: message.to_string(),
    }]
}

const TURN_RUNNING: &str = "a turn is running in this session. Cancel it and wait for it to end.";
const APPROVAL_PENDING: &str =
    "the session is waiting for an answer to a tool approval. Answer it or cancel first.";
const WORK_RUNNING: &str = "a monitor, background job, child agent or team is still running for \
     this session. Stop it first.";
const STALE: &str = "the session changed since its turns were listed. Open the list again.";
const UNKNOWN_TURN: &str = "that is not a user turn of this session.";

impl Engine {
    /// The session's user turns, with the revision a rewind or fork must
    /// name, and how many workspace files changed after each turn when the
    /// session's workspace is snapshotted. Reads the open session, or its
    /// log when it is not open or a turn holds it.
    pub async fn list_turns(&self, session_id: &str) -> Result<Vec<ServerEvent>> {
        let record = self.history_record(session_id).await?;
        let mut turns = rewind::user_turns(&record.messages);
        let workspace = record.working_dir.as_deref().map(std::path::Path::new);
        let snapshot_refusal = self
            .turn_file_counts(session_id, workspace, &mut turns)
            .await;
        Ok(vec![ServerEvent::TurnList {
            session_id: session_id.to_string(),
            revision: record.history_revision(),
            branches: self.history_branches(&record, &turns).await?,
            turns,
            snapshot_refusal,
        }])
    }

    /// The index supplies one prompt id per fork. Only a fork viewing
    /// its own source needs to read another log, since a source may have
    /// many children and the index does not keep its entire transcript.
    async fn history_branches(
        &self,
        record: &SessionRecord,
        turns: &[TurnInfo],
    ) -> Result<Vec<HistoryBranch>> {
        let mut branches = Vec::new();
        let source = record
            .lineage
            .as_ref()
            .map(|l| l.parent_session_id.as_str());
        for entry in self.store.list().await?.into_iter().rev() {
            if entry.parent_id.is_some() || entry.message_count == 0 || entry.id == record.id {
                continue;
            }
            let (relation, count, anchor) = if Some(entry.id.as_str()) == source {
                let n = record.lineage.as_ref().and_then(|l| l.copied_turns);
                let Ok(parent) = self.store.peek(&entry.id).await else {
                    // Deleted between the listing and our read.
                    continue;
                };
                (
                    BranchRelation::Source,
                    n,
                    n.and_then(|i| rewind::turn_id(&parent, i))
                        .map(str::to_owned),
                )
            } else if entry.forked_from.as_deref() == Some(&record.id) {
                (
                    BranchRelation::Fork,
                    entry.copied_turns,
                    entry.fork_prompt.clone(),
                )
            } else if source.is_some() && source == entry.forked_from.as_deref() {
                (
                    BranchRelation::Sibling,
                    entry.copied_turns,
                    entry.fork_prompt.clone(),
                )
            } else {
                continue;
            };
            let after_turn = count.filter(|n| {
                n.checked_sub(1)
                    .and_then(|i| turns.get(i))
                    .is_some_and(|turn| Some(&turn.message_id) == anchor.as_ref())
            });
            branches.push(HistoryBranch {
                title: entry.display_title(),
                session_id: entry.id,
                relation,
                after_turn,
            });
        }
        Ok(branches)
    }

    /// What the session has spent: one row per model response, the totals
    /// per model, and the session's cost. Reads the open session, or its log
    /// when it is not open or a turn holds it. The rows are the newest the
    /// client keeps; the totals are the session's own sums, over every
    /// response it ever booked.
    pub async fn cost_report(&self, session_id: &str) -> Result<Vec<ServerEvent>> {
        let record = self.history_record(session_id).await?;
        let first = record
            .spend
            .len()
            .saturating_sub(rb_schema::usage::MAX_SPEND_ROWS);
        Ok(vec![ServerEvent::CostReport {
            session_id: session_id.to_string(),
            turns: record.spend[first..].to_vec(),
            models: record.model_usage,
            session_cost: record.cost_usd,
        }])
    }

    /// Cut the open session back to its first `keep` messages, for Lua's
    /// `rb.session.rewind`. The cut goes where a rewind does: just before a
    /// user turn, so the next message must be one. Refused like any rewind
    /// while a turn runs or an approval waits.
    pub(crate) async fn rewind_to_count(
        self: Arc<Self>,
        session_id: &str,
        keep: usize,
    ) -> Result<()> {
        let record = self.history_record(session_id).await?;
        let Some(next) = record.messages.get(keep) else {
            return Err(anyhow!(
                "the session has {} messages: nothing follows message {keep}",
                record.messages.len()
            ));
        };
        if !rewind::is_user_turn(next) {
            let boundary = record.messages[..keep]
                .iter()
                .rposition(rewind::is_user_turn);
            let hint = match boundary {
                Some(index) => format!(" The last turn boundary before it is {index}."),
                None => String::new(),
            };
            return Err(anyhow!(
                "message {} does not start a user turn, and a rewind keeps whole turns.{hint}",
                keep + 1
            ));
        }
        let events = self
            .rewind_session(
                session_id,
                &next.id.clone(),
                record.history_revision(),
                rb_ipc::SnapshotRestore::Conversation,
            )
            .await?;
        for event in events {
            if let ServerEvent::HistoryRefused { message, .. } = event {
                return Err(anyhow!("{message}"));
            }
        }
        Ok(())
    }

    async fn history_record(&self, session_id: &str) -> Result<SessionRecord> {
        if let Some(handle) = self.get_session(session_id).await
            && let Ok(session) = handle.try_lock()
        {
            return Ok(session.clone());
        }
        self.store.peek(session_id).await
    }

    /// Cut the open session back to just before the user turn `message_id`,
    /// and restore the workspace files of that turn when `restore` asks for
    /// them.
    ///
    /// The session's turn slot is held for the whole operation, so no message,
    /// wake or compaction starts in the middle of it. The new record is saved
    /// before the live one is replaced: a save that fails leaves the session
    /// as it was. Every attached client gets `SessionRewound`, which carries
    /// the whole new state, so none has to work out what was removed.
    pub async fn rewind_session(
        self: Arc<Self>,
        session_id: &str,
        message_id: &str,
        expected_revision: u64,
        restore: rb_ipc::SnapshotRestore,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let op = HistoryOp::Rewind;
        let (Some(session), Some(_)) = (
            self.get_session(session_id).await,
            self.get_runtime(session_id).await,
        ) else {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::NotOpen,
                "the session is not open in the daemon.",
            ));
        };
        if self.session_awaiting_approval(session_id).await {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::ApprovalPending,
                APPROVAL_PENDING,
            ));
        }
        let Some(slot) = TurnRunner::new(self.clone()).claim(session_id).await else {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::TurnRunning,
                TURN_RUNNING,
            ));
        };
        let result = self
            .rewind_claimed(session_id, &session, message_id, expected_revision, restore)
            .await;
        // A wake or a message that arrived while the slot was ours runs now.
        slot.release();
        result
    }

    async fn rewind_claimed(
        &self,
        session_id: &str,
        session: &SessionHandle,
        message_id: &str,
        expected_revision: u64,
        restore: rb_ipc::SnapshotRestore,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let op = HistoryOp::Rewind;
        let jobs_running = self
            .job_snapshot(session_id)
            .iter()
            .any(|job| job.status == rb_ipc::JobStatus::Running);
        // An isolated background child works in a copy under the data
        // directory, so it never touches the files this rewind restores and
        // does not block it. A shared one works in this very workspace and
        // is named so the caller can cancel it. Jobs, teams and monitors
        // refuse as before.
        if jobs_running || self.teams_or_monitors_live(session_id).await {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::WorkRunning,
                WORK_RUNNING,
            ));
        }
        if let Some(message) = self.shared_child_running(session_id).await {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::WorkRunning,
                &message,
            ));
        }

        // Everything that can refuse the rewind is checked before any file
        // is touched, in every restore mode: a stale picker or an unknown
        // turn must not restore files first and cut nothing after, least
        // of all when what it would write back includes another client's
        // edits. The record is read under its lock; the turn slot is held,
        // so it cannot change while the restore runs.
        {
            let live = session.lock().await;
            if live.history_revision() != expected_revision {
                return Ok(refused(
                    session_id,
                    op,
                    HistoryRefusal::StaleRevision,
                    STALE,
                ));
            }
            if rewind::rewind(&live, message_id).is_err() {
                return Ok(refused(
                    session_id,
                    op,
                    HistoryRefusal::UnknownTurn,
                    UNKNOWN_TURN,
                ));
            }
        }

        // The files of the turn go back first, before anything of the
        // session changes: a restore that cannot happen leaves the rewind
        // as it found the session. A `code` rewind is only this — the
        // conversation stays. A restore waits for every other session
        // working in this workspace to be idle, or it would race its turn
        // and put back files under its hands.
        let mut code = None;
        let mut restore_notice = None;
        if restore != rb_ipc::SnapshotRestore::Conversation {
            if let Some(message) = self.workspace_busy(session_id).await {
                return Ok(refused(
                    session_id,
                    op,
                    HistoryRefusal::WorkRunning,
                    &message,
                ));
            }
            let (restored, unavailable) = self.restore_workspace(session_id, message_id).await;
            code = restored;
            if let Some(reason) = unavailable {
                if restore == rb_ipc::SnapshotRestore::Code {
                    return Ok(refused(
                        session_id,
                        op,
                        HistoryRefusal::UnknownTurn,
                        &format!("the files were not restored: {reason}"),
                    ));
                }
                restore_notice = Some(format!(
                    "the files were not restored: {reason}. Only the conversation was rewound."
                ));
            }
        }
        if restore == rb_ipc::SnapshotRestore::Code {
            // The files are back and the conversation stays as it is. The
            // clients are told the session's whole state, as any rewind
            // tells them, so what changed can be said from it.
            let event = self.code_restore_event(session_id, session, code).await?;
            tracing::info!(session_id, "session files restored without a cut");
            let events = match self.get_bus(session_id).await {
                Some(bus) => {
                    bus.send(event);
                    Vec::new()
                }
                None => vec![event],
            };
            return Ok(events);
        }

        let mut live = session.lock().await;
        // Record first: reload reads the record before taking this lifecycle
        // lock, while mode selection persists without taking the record lock.
        // Keep the installed runtime and its selection fixed through the save.
        let lifecycle = self.sessions.mode_lock(session_id);
        let guard = lifecycle.lock().await;
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let from_mode = runtime.current_mode().await;
        if live.history_revision() != expected_revision {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::StaleRevision,
                STALE,
            ));
        }
        // The store holds the plugins' entries as they are now. The record's
        // list is a mirror of what was last loaded.
        live.entries = self.store.entries(session_id);
        let Ok(rewound) = rewind::rewind(&live, message_id) else {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::UnknownTurn,
                UNKNOWN_TURN,
            ));
        };
        let removed = rewound.removed;
        let kept_messages = live.messages.len() - removed;
        let mut next = rewound.record;

        // The model, effort and mode the turns that stay ran under. What
        // cannot be restored stays as it is, and the transcript says so.
        let mut notice = None;
        let mut slot = None;
        let mut mode = from_mode.clone();
        // A mode the turns ran under whose reviewer is no longer named stays
        // wanted, not run: the session keeps its mode meanwhile.
        let mut unreviewed = None;
        if let Some(settings) = &rewound.settings {
            next.reasoning_effort = settings.reasoning_effort;
            if runtime.engine.has_mode(&settings.mode)
                && !runtime.engine.reviewer_missing(&settings.mode).is_empty()
            {
                unreviewed = Some(settings.mode.clone());
            } else if runtime.engine.has_mode(&settings.mode) {
                mode = settings.mode.clone();
            } else {
                notice = Some(format!(
                    "permission mode {} no longer exists, so the session stays in {}.",
                    settings.mode, from_mode
                ));
            }
            let current = self.session_selection(session_id).await;
            if current != (settings.provider.clone(), settings.model.clone()) {
                match self
                    .provider_slot(session_id, &settings.provider, &settings.model)
                    .await
                {
                    Ok(built) => {
                        next.provider_name = settings.provider.clone();
                        next.model_name = settings.model.clone();
                        slot = Some(built);
                    }
                    Err(e) => {
                        notice = Some(format!(
                            "could not go back to {}/{}: {e:#}. The session stays on {}/{}.",
                            settings.provider, settings.model, current.0, current.1
                        ));
                    }
                }
            }
        }

        // The mode the rewind goes back to is saved when it runs; a wanted
        // one that cannot leaves the saved choice as it was.
        if unreviewed.is_none() {
            next.permission_mode = Some(mode.clone());
        }

        // Saved first: a failed save leaves the live session untouched. The
        // entries the plugins wrote after the cut go with it, in the same
        // log replacement as the cut transcript, and come back on a pre-commit
        // failure. A committed rename succeeds even if directory sync warns.
        // The save also moves where new entries are anchored to the cut
        // transcript, so the count goes back with the list.
        let entries_before = self.store.entries_snapshot(session_id);
        self.store.truncate_entries(session_id, kept_messages);
        if let Err(e) = self.log.save_rewind(&next).await {
            self.store.restore_entries(session_id, entries_before);
            return Err(e);
        }
        *live = next.clone();
        drop(live);

        if let Some(slot) = slot {
            self.providers.select(session_id, slot).await;
        }
        match unreviewed {
            Some(wanted) => {
                *runtime.lost_mode.lock().unwrap_or_else(|e| e.into_inner()) = Some(wanted);
            }
            // Going back to another mode is a choice of it; the same mode
            // leaves what the session waits for as it is.
            None if mode != from_mode => {
                runtime.take_mode_if_reviewed(mode.clone()).await;
            }
            None => runtime.set_mode(mode.clone()).await,
        }
        self.update_status(session_id, |status| status.set_mode(&mode))
            .await;
        runtime.tool_state.forget_context().await;

        let (provider, model) = self.session_selection(session_id).await;
        let reasoning_effort = self
            .effective_effort(&provider, &model, next.reasoning_effort)
            .await;
        let permission_mode = mode.clone();
        let mode_stamp = self.sessions.next_mode_stamp(session_id);
        drop(guard);
        let tail = crate::TranscriptTail::of(&next.messages);
        let event = ServerEvent::SessionRewound {
            session_id: session_id.to_string(),
            revision: next.history_revision(),
            removed_messages: removed,
            messages: tail.messages,
            earlier: tail.earlier,
            permission_mode,
            mode_stamp: Some(mode_stamp),
            usage_total: next.usage_total,
            last_context_tokens: next.last_context_tokens,
            session_cost: next.cost_usd,
            context_window: self.model_catalog().context_window(&provider, &model),
            provider,
            model,
            reasoning_effort: Some(reasoning_effort),
            code,
            notice: notice.or(restore_notice),
        };
        tracing::info!(session_id, removed, "session rewound");
        let unavailable = runtime.unavailable_notice(session_id).await;
        let events = match self.get_bus(session_id).await {
            Some(bus) => {
                bus.send(event);
                if let Some(notice) = unavailable {
                    bus.send(notice);
                }
                Vec::new()
            }
            None => [event].into_iter().chain(unavailable).collect(),
        };
        self.announce_mode_change(&runtime, session_id, from_mode, mode)
            .await;
        Ok(events)
    }

    /// The `SessionRewound` for a change that put workspace files back
    /// without cutting anything (`code` restore mode, `/redo`): nothing of
    /// the session changed, so its whole state is told as it is, with what
    /// the files did in `code`. The session can close while the files come
    /// back, so its runtime is asked, not assumed.
    async fn code_restore_event(
        &self,
        session_id: &str,
        session: &SessionHandle,
        code: Option<rb_ipc::CodeRestore>,
    ) -> Result<ServerEvent> {
        let live = session.lock().await;
        let Some(runtime) = self.get_runtime(session_id).await else {
            return Err(anyhow!(
                "the session closed while its files were being restored"
            ));
        };
        let mode = runtime.current_mode().await;
        let (provider, model) = self.session_selection(session_id).await;
        let reasoning_effort = self
            .effective_effort(&provider, &model, live.reasoning_effort)
            .await;
        let tail = crate::TranscriptTail::of(&live.messages);
        Ok(ServerEvent::SessionRewound {
            session_id: session_id.to_string(),
            revision: live.history_revision(),
            removed_messages: 0,
            messages: tail.messages,
            earlier: tail.earlier,
            permission_mode: mode,
            mode_stamp: Some(self.sessions.next_mode_stamp(session_id)),
            usage_total: live.usage_total.clone(),
            last_context_tokens: live.last_context_tokens,
            session_cost: live.cost_usd,
            context_window: self.model_catalog().context_window(&provider, &model),
            provider,
            model,
            reasoning_effort: Some(reasoning_effort),
            code,
            notice: None,
        })
    }

    /// Another session whose working directory is this session's workspace,
    /// holds it, or sits inside it, with a turn, a job, a child agent or a
    /// team member mid-task live. Either direction of containment counts:
    /// a turn in a subdirectory works the same files through its own shadow
    /// repo, and nothing serializes the two. A code restore would race that
    /// work and put files back under its hands, so the rewind waits; the
    /// message names the session. An armed monitor or an idle team in the
    /// other session does not count: neither is writing the files.
    ///
    /// The session's own record is not read: the caller holds its turn
    /// slot. The other sessions' records are read without waiting (a locked
    /// record means a turn runs, and that session is caught by the turn
    /// check), falling back to the log.
    async fn workspace_busy(&self, session_id: &str) -> Option<String> {
        let workspace = self.snapshot_workspace_of(session_id).await?;
        let Ok(canonical) = std::fs::canonicalize(&workspace) else {
            return None;
        };
        let others: Vec<String> = self.sessions.runtimes().await.keys().cloned().collect();
        for other in others {
            if other == session_id {
                continue;
            }
            let dir = match self.get_session(&other).await {
                Some(handle) => match handle.try_lock() {
                    Ok(record) => record.working_dir.clone(),
                    Err(_) => self
                        .store
                        .peek(&other)
                        .await
                        .ok()
                        .and_then(|record| record.working_dir),
                },
                None => continue,
            };
            let Some(dir) = dir.and_then(|dir| std::fs::canonicalize(&dir).ok()) else {
                continue;
            };
            if canonical != dir && !canonical.starts_with(&dir) && !dir.starts_with(&canonical) {
                continue;
            }
            if self.workspace_work_running(&other).await {
                return Some(format!(
                    "another session in this workspace ({other}) has a turn, a job, a child \
                     agent or a team member running. Stop it before restoring files."
                ));
            }
        }
        None
    }

    /// Put the workspace files back the way they were right before the last
    /// code restore (`/redo`), without touching the transcript. Guarded and
    /// refused like a rewind, with `HistoryOp::Redo` naming the refusals;
    /// replies `SessionRewound` to every attached client.
    pub async fn redo_restore(self: Arc<Self>, session_id: &str) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let op = HistoryOp::Redo;
        let (Some(session), Some(_)) = (
            self.get_session(session_id).await,
            self.get_runtime(session_id).await,
        ) else {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::NotOpen,
                "the session is not open in the daemon.",
            ));
        };
        if self.session_awaiting_approval(session_id).await {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::ApprovalPending,
                APPROVAL_PENDING,
            ));
        }
        let Some(slot) = TurnRunner::new(self.clone()).claim(session_id).await else {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::TurnRunning,
                TURN_RUNNING,
            ));
        };
        let result = self.redo_claimed(session_id, &session).await;
        // A wake or a message that arrived while the slot was ours runs now.
        slot.release();
        result
    }

    async fn redo_claimed(
        &self,
        session_id: &str,
        session: &SessionHandle,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let op = HistoryOp::Redo;
        let jobs_running = self
            .job_snapshot(session_id)
            .iter()
            .any(|job| job.status == rb_ipc::JobStatus::Running);
        if jobs_running || self.has_background_work(session_id).await {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::WorkRunning,
                WORK_RUNNING,
            ));
        }
        if let Some(message) = self.workspace_busy(session_id).await {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::WorkRunning,
                &message,
            ));
        }
        let (code, unavailable) = self.redo_workspace(session_id).await;
        if let Some(reason) = unavailable {
            // The store's stale-entry message is a sentence of its own;
            // every other reason is why no restore exists to put back.
            let message = if reason == rb_tools::snapshots::REDO_STALE {
                reason
            } else {
                format!("there is no code restore to put back: {reason}")
            };
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::UnknownTurn,
                &message,
            ));
        }
        let event = self.code_restore_event(session_id, session, code).await?;
        tracing::info!(session_id, "the last code restore was put back");
        Ok(match self.get_bus(session_id).await {
            Some(bus) => {
                bus.send(event);
                Vec::new()
            }
            None => vec![event],
        })
    }

    /// Copy the session into a new one, through the turn before
    /// `message_id` or whole. The source is only read. The copy is saved and
    /// not opened.
    pub async fn fork_session(
        &self,
        session_id: &str,
        message_id: Option<&str>,
        expected_revision: Option<u64>,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let op = HistoryOp::Fork;
        let record = match self.get_session(session_id).await {
            Some(handle) => {
                if self.session_awaiting_approval(session_id).await {
                    return Ok(refused(
                        session_id,
                        op,
                        HistoryRefusal::ApprovalPending,
                        APPROVAL_PENDING,
                    ));
                }
                // The approval check can yield to a new turn. Take a
                // consistent snapshot now, without waiting out a provider
                // request while the connection is handling this fork.
                let Some(live) = handle
                    .try_lock()
                    .ok()
                    .filter(|_| !self.turn_slots.is_held(session_id))
                else {
                    return Ok(refused(
                        session_id,
                        op,
                        HistoryRefusal::TurnRunning,
                        TURN_RUNNING,
                    ));
                };
                let mut record = live.clone();
                // What plugins kept goes into the copy as it is now.
                record.entries = self.store.entries(session_id);
                // Renames live in the store, independently of the turn's record.
                if let Some(entry) = self.store.cached_entry(session_id) {
                    record.title = entry.title;
                }
                record
            }
            None => self.store.peek(session_id).await?,
        };
        if expected_revision.is_some_and(|expected| expected != record.history_revision()) {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::StaleRevision,
                STALE,
            ));
        }
        let Ok(mut copy) = rewind::fork(&record, message_id) else {
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::UnknownTurn,
                UNKNOWN_TURN,
            ));
        };
        if copy.messages.is_empty() {
            return Err(anyhow!(
                "nothing to fork: the conversation has no messages before that turn"
            ));
        }
        // The new branch shares the workspace as it is now. A fork does
        // not move Git back to the source's starting revision.
        if let Some(dir) = copy.working_dir.as_deref() {
            copy.checkout = rb_tools::git_status::starting_checkout(&self.exec, dir.as_ref()).await;
        }
        if let Err(error) = self.save_fork(&record, &copy, message_id).await {
            // Only this fresh UUID's staging directory. The first save
            // may have acquired a writer lock before its write failed.
            if self.store.delete(&copy.id).await.is_err() {
                self.store.release(&copy.id).await;
            }
            return Ok(refused(
                session_id,
                op,
                HistoryRefusal::CopyFailed,
                &format!("could not create the fork: {error:#}"),
            ));
        }
        // Nobody writes the copy yet. Whoever opens it takes its lock.
        self.store.release(&copy.id).await;
        tracing::info!(session_id, fork = %copy.id, messages = copy.messages.len(), "session forked");
        Ok(vec![ServerEvent::SessionForked {
            source_session_id: session_id.to_string(),
            session_id: copy.id,
            message_count: copy.messages.len(),
        }])
    }

    async fn save_fork(
        &self,
        record: &SessionRecord,
        copy: &SessionRecord,
        message_id: Option<&str>,
    ) -> Result<()> {
        // The copy refers to the pictures of its parent by hash. They come
        // along, so the fork opens with its images whatever becomes of the
        // parent. So do the pictures of the turn the fork was cut before: a
        // client puts that prompt back in the input box and sends it again
        // with them.
        let mut hashes = rb_agent::images::blob_hashes(&copy.messages);
        let cut = record
            .messages
            .iter()
            .find(|m| Some(m.id.as_str()) == message_id);
        for hash in rb_agent::images::blob_hashes(cut.map(std::slice::from_ref).unwrap_or_default())
        {
            if !hashes.contains(&hash) {
                hashes.push(hash);
            }
        }
        if !hashes.is_empty() {
            let from = rb_agent::session::blobs::BlobStore::new(self.store.blob_dir_of(record));
            let to = rb_agent::session::blobs::BlobStore::new(self.store.blob_dir_of(copy));
            tokio::task::spawn_blocking(move || -> Result<()> {
                to.import(&from, &hashes)?;
                anyhow::ensure!(
                    hashes.iter().all(|hash| to.contains(hash)),
                    "a picture is missing from the source session"
                );
                Ok(())
            })
            .await??;
        }
        // Publish the new log only after every referenced blob is in place.
        self.log.save(copy).await
    }
}
