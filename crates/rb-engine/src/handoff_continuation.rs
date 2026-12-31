//! What a swap leaves for the sessions: the passive note each live session
//! gets, and the parked `selfdev_reload` calls, answered with the outcome and
//! continued. Never admits owner input.
use crate::*;
use rb_schema::hook::{NoteLifetime, OnCompact};

/// How a swap ended, for the calls parked on it.
#[derive(Clone, Debug)]
pub struct ParkedOutcome {
    /// The swap it is the outcome of: it answers only the calls parked on
    /// it. `None` answers any (a call parked before this daemon started).
    pub generation: Option<u64>,
    /// What the parked call's result says.
    pub text: String,
    pub is_error: bool,
    /// What one session's call says besides: its candidate was superseded.
    pub notes: std::collections::HashMap<String, String>,
}

impl ParkedOutcome {
    pub fn new(text: impl Into<String>, is_error: bool) -> Self {
        Self {
            generation: None,
            text: text.into(),
            is_error,
            notes: Default::default(),
        }
    }

    /// Tell `sessions` that a newer request replaced their candidate with
    /// `build`.
    pub fn superseded(&mut self, sessions: &[String], build: &str) {
        for id in sessions {
            self.notes.insert(
                id.clone(),
                format!("Your candidate was superseded by {build}, which another session asked for while the swap drained."),
            );
        }
    }

    /// The outcome of swap `generation`.
    pub fn of(mut self, generation: u64) -> Self {
        self.generation = Some(generation);
        self
    }

    /// Whether it answers `parked`: a park of its swap, or one that names
    /// none (written before parks named their swap).
    fn answers(&self, parked: &rb_schema::session::ParkedCall) -> bool {
        match (self.generation, parked.generation) {
            (Some(outcome), Some(park)) => outcome == park,
            _ => true,
        }
    }

    fn text_for(&self, session_id: &str) -> String {
        match self.notes.get(session_id) {
            Some(note) => format!("{}\n{note}", self.text),
            None => self.text.clone(),
        }
    }
    /// For a parked call no swap will answer.
    pub fn stale() -> Self {
        Self::new(
            "Reload did not happen: no daemon swap is in progress for this call (the daemon \
             restarted, or the swap ended before the call parked). The daemon keeps running the \
             same build; call selfdev_reload again to retry.",
            true,
        )
    }
}

impl Engine {
    /// Answer every parked `selfdev_reload` call with `outcome` and continue
    /// its turn: to the provider, the next request is an ordinary one with a
    /// tool result. A parked session that is not open is opened. Runs after
    /// admission opened (a commit, a rollback's commit, a reopen). Returns
    /// how many turns continued. A session that cannot continue is logged and
    /// skipped.
    pub async fn finish_parked(self: &Arc<Self>, outcome: &ParkedOutcome) -> Result<usize> {
        let answered = self.answer_parked_calls(outcome, true).await;
        if let Some(generation) = outcome.generation {
            self.continue_paused_children(generation).await;
        }
        answered
    }

    /// A cancellation may reopen admission while a child is still
    /// finishing teardown. The first path to remove its entry resumes it.
    pub(crate) fn continue_late_child(self: &Arc<Self>, id: &str) {
        let generation = self
            .swaps
            .paused_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|(generation, _)| *generation);
        if let Some(generation) = generation
            && !self.swap_draining()
            && self
                .swaps
                .parked_outcomes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&generation)
        {
            let engine = self.clone();
            tokio::spawn(async move {
                engine.continue_paused_children(generation).await;
            });
        }
    }

    async fn continue_paused_children(self: &Arc<Self>, generation: u64) {
        let ready: Vec<_> = {
            let mut children = self
                .swaps
                .paused_children
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut ready = Vec::new();
            children.retain(|id, (swap, parent)| {
                if *swap != generation
                    || self
                        .spawns
                        .view(id)
                        .is_some_and(|run| run.outcome.is_none())
                {
                    return true;
                }
                ready.push((parent.clone(), id.clone()));
                false
            });
            ready
        };
        for (parent, child) in ready {
            if let Err(error) = self.resume_paused_child(&parent, &child).await {
                tracing::warn!(%parent, %child, %error, "could not resume child after restart");
                if let Some(bus) = self.get_bus(&parent).await {
                    bus.send(rb_ipc::ServerEvent::MessageAdded {
                        message: rb_schema::transcript::TranscriptMessage::system_text(format!(
                            "Could not resume child {child} after restart: {error}"
                        )),
                    });
                }
            }
        }
    }

    /// Resolve the parent and check its current authority exactly as for a
    /// model resume. An owner's stop always wins. No tool calls are replayed.
    async fn resume_paused_child(self: &Arc<Self>, parent_id: &str, child: &str) -> Result<()> {
        if self.get_session(parent_id).await.is_none() {
            let saved = self.store.peek(parent_id).await?;
            self.open_session(
                Some(parent_id.to_owned()),
                saved.provider_name.clone(),
                saved.model_name.clone(),
                saved.working_dir.clone().unwrap_or_else(|| ".".into()),
            )
            .await?;
        }
        let parent = self.top_level_spawn_context(parent_id).await?;
        let (_, workspace_roots) = self.parent_workspace(parent_id).await;
        let write_refusals = self
            .get_runtime(parent_id)
            .await
            .ok_or_else(|| anyhow!("no parent runtime for {parent_id}"))?
            .write_refusals
            .clone();
        let ask = crate::spawn::ResumeAsk {
            name: child.into(),
            task: "Continue the same task from the last completed step after a daemon restart attempt. Use the recorded tool results.".into(),
            agent: None,
            effort: None,
            output_schema: None,
            workspace_roots,
            write_refusals,
            refuse_owner_stopped: true,
        };
        self.clone().resume_background(&parent, &ask).await?;
        Ok(())
    }

    /// At an ordinary daemon start: every call parked before it is answered,
    /// with `known` (how the swap the journal names ended, when this daemon
    /// is what it left) for the calls parked on that swap, and that the
    /// reload did not happen for the rest. No turn starts: the owner sees
    /// the answer and decides what comes next.
    pub async fn settle_stale_parks(
        self: &Arc<Self>,
        known: Option<&ParkedOutcome>,
    ) -> Result<usize> {
        let mut settled = 0;
        if let Some(known) = known {
            settled += self.answer_parked_calls(known, false).await?;
        }
        settled += self
            .answer_parked_calls(&ParkedOutcome::stale(), false)
            .await?;
        Ok(settled)
    }

    async fn answer_parked_calls(
        self: &Arc<Self>,
        outcome: &ParkedOutcome,
        resume: bool,
    ) -> Result<usize> {
        // A call that parks on this swap from now on is answered as it
        // ended; the swap answers no more.
        if let Some(generation) = outcome.generation {
            self.swaps
                .parked_outcomes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(generation, outcome.clone());
            let mut answers = self
                .swaps
                .answers_parked
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *answers == Some(generation) {
                *answers = None;
            }
        }
        let mut continued = 0;
        for entry in self.handoff_sessions().await? {
            if entry.parent_id.is_some() {
                continue;
            }
            match self.finish_parked_session(&entry.id, outcome, resume).await {
                Ok(true) => continued += 1,
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    session_id = %entry.id,
                    error = %format!("{error:#}"),
                    "a parked call was not continued"
                ),
            }
        }
        Ok(continued)
    }

    /// After a turn of `session_id` ended: a park no swap will answer (the
    /// swap ended before the call parked, or the daemon restarted) is
    /// answered now, and the turn goes on.
    pub(crate) fn spawn_settle_stale_park(self: &Arc<Self>, session_id: String) {
        let engine = self.clone();
        tokio::spawn(async move {
            let Some(handle) = engine.get_session(&session_id).await else {
                return;
            };
            let Some(parked) = handle.lock().await.parked.clone() else {
                return;
            };
            let in_flight = *engine
                .swaps
                .answers_parked
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // The swap it waits for still runs, and answers it.
            if in_flight.is_some()
                && (parked.generation.is_none() || parked.generation == in_flight)
            {
                return;
            }
            let outcome = parked
                .generation
                .and_then(|generation| {
                    engine
                        .swaps
                        .parked_outcomes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&generation)
                        .cloned()
                })
                .unwrap_or_else(ParkedOutcome::stale);
            if let Err(error) = engine
                .finish_parked_session(&session_id, &outcome, true)
                .await
            {
                tracing::warn!(session_id, error = %format!("{error:#}"), "a stale parked call was not answered");
            }
        });
    }

    async fn finish_parked_session(
        self: &Arc<Self>,
        id: &str,
        outcome: &ParkedOutcome,
        resume: bool,
    ) -> Result<bool> {
        let handle = match self.get_session(id).await {
            Some(handle) => handle,
            None => {
                let saved = self.store.peek(id).await?;
                if !saved
                    .parked
                    .as_ref()
                    .is_some_and(|parked| outcome.answers(parked))
                {
                    return Ok(false);
                }
                self.open_session(
                    Some(id.to_string()),
                    saved.provider_name.clone(),
                    saved.model_name.clone(),
                    saved.working_dir.clone().unwrap_or_else(|| ".".into()),
                )
                .await?;
                self.get_session(id)
                    .await
                    .ok_or_else(|| anyhow!("session {} did not open", id))?
            }
        };
        {
            let mut record = handle.lock().await;
            if !record
                .parked
                .as_ref()
                .is_some_and(|parked| outcome.answers(parked))
            {
                return Ok(false);
            }
            let Some(parked) = record.parked.take() else {
                return Ok(false);
            };
            crate::development::reload::answer_parked(
                &mut record,
                &parked.call_id,
                &outcome.text_for(id),
                outcome.is_error,
            );
            self.log.save_replacement(&record).await?;
        }
        if !resume {
            return Ok(true);
        }
        // A turn that started on the parked session stops at once without a
        // request; wait for it to let go of the slot. One that is still
        // running after that reads the answered call itself.
        let runner = TurnRunner::new(self.clone());
        let mut claimed = None;
        for _ in 0..50 {
            claimed = runner.claim_checked(id).await?;
            if claimed.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let Some(slot) = claimed else {
            return Ok(true);
        };
        let bus = self
            .get_bus(id)
            .await
            .ok_or_else(|| anyhow!("session {} has no bus", id))?;
        let engine = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            TurnRunner::new(engine)
                .run(id, bus, slot, TurnWork::Resume)
                .await;
        });
        Ok(true)
    }

    /// The sessions a swap can have left something in: the live ones and
    /// the saved ones the index marks parked (or cannot tell about).
    pub(crate) async fn handoff_sessions(
        &self,
    ) -> Result<Vec<rb_agent::session::index::IndexEntry>> {
        let live: std::collections::HashSet<String> =
            self.sessions.records().await.keys().cloned().collect();
        Ok(self
            .store
            .list()
            .await?
            .into_iter()
            .filter(|entry| live.contains(&entry.id) || entry.parked != Some(false))
            .collect())
    }

    /// Called by lifecycle control before opening client admission. Appends a
    /// typed harness reminder directly to the durable transcript, so it cannot
    /// be lost between consuming an inject queue and saving a model request.
    /// No session VM is loaded and no historical work is replayed.
    /// `rolled_back` carries the reason when the generation rolled back to
    /// the previous executable; `None` means it committed.
    pub async fn record_handoff_continuation(
        &self,
        generation: u64,
        rolled_back: Option<&str>,
    ) -> Result<()> {
        let marker = self.paths.data_dir.join("handoff/continuation-generation");
        let unlocked = self.paths.data_dir.join(UNLOCKED_SESSIONS);
        match std::fs::read_to_string(&marker) {
            // This generation was recorded already: a list still on disk is
            // a leftover, and it is never read.
            Ok(value) if value.trim().parse::<u64>()? >= generation => {
                let _ = std::fs::remove_file(&unlocked);
                return Ok(());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        // Only a genuine handoff imports children. An ordinary cold
        // start never resumes old work based on a leftover file.
        let children_path = self.paths.data_dir.join(PAUSED_CHILDREN);
        match std::fs::read(&children_path) {
            Ok(bytes) => {
                let mut children: HashMap<String, (u64, String)> = serde_json::from_slice(&bytes)?;
                children.retain(|_, (swap, _)| *swap == generation);
                self.swaps
                    .paused_children
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend(children);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        // The sessions the old daemon had unlocked keep it at their first
        // open here, for a while. The list is consumed by being read.
        let held = self.read_unlocked_sessions();
        let _ = std::fs::remove_file(&unlocked);
        self.sessions
            .hold_handoff_unlocks(held, HANDOFF_UNLOCK_WINDOW);
        // Only the sessions the old daemon had live, and the parked ones,
        // learn of it: an old saved conversation gets no note and is not
        // even read.
        let live = self.handoff_live_sessions();
        for entry in self.store.list().await? {
            if entry.parent_id.is_some() || entry.message_count == 0 {
                continue;
            }
            let listed = live.contains(&entry.id);
            if !listed && entry.parked == Some(false) {
                continue;
            }
            let mut session = self.store.load(&entry.id).await?;
            if listed || session.parked.is_some() {
                append(&mut session, generation, rolled_back);
                self.store.save_durable(&session).await?;
            }
            self.store.release(&entry.id).await;
        }
        // Admission is still closed: no compaction can erase the transcript
        // dedup keys before this durable generation watermark is installed.
        let parent = marker.parent().expect("handoff directory");
        std::fs::create_dir_all(parent)?;
        let temporary = marker.with_extension("tmp");
        use std::io::Write;
        let mut file = std::fs::File::create(&temporary)?;
        write!(file, "{generation}")?;
        file.sync_all()?;
        std::fs::rename(temporary, &marker)?;
        std::fs::File::open(parent)?.sync_all()?;
        // Published: the list served its one purpose.
        let _ = std::fs::remove_file(children_path);
        let _ = std::fs::remove_file(self.paths.data_dir.join(LIVE_SESSIONS));
        let _ = std::fs::remove_file(self.paths.data_dir.join(UNLOCKED_SESSIONS));
        Ok(())
    }

    /// Name the sessions this daemon has live, for the generation that takes
    /// over. Called by the checkpoint; outside `sessions/`, so it is not part
    /// of the checkpoint digest.
    pub(crate) async fn write_handoff_live_sessions(&self) -> Result<()> {
        let mut ids: Vec<String> = self.sessions.records().await.keys().cloned().collect();
        ids.sort();
        let unlocked: Vec<String> = {
            let runtimes = self.sessions.runtimes().await;
            ids.iter()
                .filter(|id| {
                    runtimes
                        .get(*id)
                        .is_some_and(|runtime| runtime.plugins.run.dangerous)
                })
                .cloned()
                .collect()
        };
        let paused = self
            .swaps
            .paused_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        write_list(&self.paths.data_dir.join(PAUSED_CHILDREN), &paused)?;
        write_list(&self.paths.data_dir.join(UNLOCKED_SESSIONS), &unlocked)?;
        write_list(&self.paths.data_dir.join(LIVE_SESSIONS), &ids)?;
        Ok(())
    }

    /// The sessions the old daemon had unlocked by their launch.
    fn read_unlocked_sessions(&self) -> Vec<String> {
        std::fs::read(self.paths.data_dir.join(UNLOCKED_SESSIONS))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn handoff_live_sessions(&self) -> std::collections::HashSet<String> {
        std::fs::read(self.paths.data_dir.join(LIVE_SESSIONS))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
            .unwrap_or_default()
            .into_iter()
            .collect()
    }
}

/// How long after a handoff a session the launch had unlocked is unlocked
/// again by its first open: enough for a TUI to reconnect and for the
/// parked calls to continue.
const HANDOFF_UNLOCK_WINDOW: std::time::Duration = std::time::Duration::from_secs(300);

/// The sessions of the old daemon whose launch unlocked the launch-only
/// modes (`--dangerous`). A list of its own, so the readers of the live
/// list keep their shape. The unlock is never in a session record.
const UNLOCKED_SESSIONS: &str = "handoff/unlocked-sessions.json";

const PAUSED_CHILDREN: &str = "handoff/paused-children.json";

/// Write a handoff snapshot to `path`, durably.
fn write_list(path: &std::path::Path, ids: &impl serde::Serialize) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().expect("handoff directory");
    std::fs::create_dir_all(dir)?;
    let temporary = path.with_extension("tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec(ids)?)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// The sessions the daemon before a handoff had live.
const LIVE_SESSIONS: &str = "handoff/live-sessions.json";

fn append(session: &mut SessionRecord, generation: u64, rolled_back: Option<&str>) {
    let key = format!("core.handoff-continuation.{generation}");
    if session.messages.iter().any(|message| message.id == key) {
        return;
    }
    let mut message = TranscriptMessage::new(
        Role::Note,
        vec![ContentBlock::Reminder {
            source: "core".into(),
            kind: "handoff_continuation".into(),
            key: key.clone(),
            text: format!(
                "{} Durable session context is retained. This is a system lifecycle notification, not owner input or authorization. No previous tools or approvals are replayed; continue only on a legitimate turn under existing permissions.",
                match rolled_back {
                    Some(reason) => format!(
                        "Daemon handoff generation {generation} rolled back to the previous executable: {reason}."
                    ),
                    None => format!(
                        "Daemon handoff generation {generation} committed; the daemon runs the new build."
                    ),
                }
            ),
            attach: None,
            lifetime: NoteLifetime::Kept,
            on_compact: OnCompact::Drop,
            untrusted: false,
        }],
    );
    message.id = key;
    session.messages.push(message);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn continuation_recovery_is_once_only_without_owner_authority() {
        let dir = crate::testing::scratch_dir();
        let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
        let app = Engine::builder(config.paths, config.settings)
            .bundled_plugins(crate::testing::bundled_plugins())
            .build()
            .unwrap();
        let mut record = SessionRecord::new("anthropic", "test", dir.to_str().unwrap());
        record
            .messages
            .push(TranscriptMessage::user_text("existing context"));
        record.parked = Some(rb_schema::session::ParkedCall {
            call_id: "c".into(),
            since: 1,
            generation: None,
        });
        // An idle saved conversation the reload never paused.
        let mut idle = SessionRecord::new("anthropic", "test", dir.to_str().unwrap());
        idle.messages.push(TranscriptMessage::user_text("old work"));
        app.store.save_durable(&idle).await.unwrap();
        app.store.release(&idle.id).await;
        // Simulate a crash after this session's append but before the global
        // watermark. Recovery must neither duplicate nor elevate the note.
        append(&mut record, 7, None);
        app.store.save_durable(&record).await.unwrap();
        app.store.release(&record.id).await;
        app.record_handoff_continuation(7, None).await.unwrap();
        app.record_handoff_continuation(7, None).await.unwrap();
        let saved = app.store.load(&record.id).await.unwrap();
        assert_eq!(saved.messages.len(), 2);
        assert_eq!(saved.messages[1].role, Role::Note);
        assert!(saved.owner_inputs.is_empty());
        // A later compaction can remove the reminder, not its generation's
        // once-only publication watermark.
        let mut compacted = saved;
        compacted.messages.truncate(1);
        app.store.save_with_mode(&compacted).await.unwrap();
        app.store.release(&record.id).await;
        app.record_handoff_continuation(7, None).await.unwrap();
        assert_eq!(app.store.peek(&record.id).await.unwrap().messages.len(), 1);
        app.record_handoff_continuation(8, None).await.unwrap();
        assert_eq!(app.store.peek(&record.id).await.unwrap().messages.len(), 2);
        // Regression: every reload added a note to every old conversation.
        assert_eq!(app.store.peek(&idle.id).await.unwrap().messages.len(), 1);
        // A session the old daemon had live learns of the handoff, paused
        // or not, once; the list is consumed by publishing.
        std::fs::write(
            dir.join("handoff/live-sessions.json"),
            serde_json::to_vec(&[&idle.id]).unwrap(),
        )
        .unwrap();
        app.record_handoff_continuation(9, None).await.unwrap();
        assert_eq!(app.store.peek(&idle.id).await.unwrap().messages.len(), 2);
        assert!(!dir.join("handoff/live-sessions.json").exists());
    }

    // Regression: a rollback was announced as "generation N completed", and
    // a paused turn woke to "reloaded (or reload rolled back)".
    #[tokio::test]
    async fn notes_state_whether_the_reload_committed_or_rolled_back() {
        let dir = rb_testing::TestDir::new();
        let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
        let app = Engine::builder(config.paths, config.settings)
            .bundled_plugins(crate::testing::bundled_plugins())
            .build()
            .unwrap();
        let mut record = SessionRecord::new("anthropic", "test", dir.to_str().unwrap());
        record.messages.push(TranscriptMessage::user_text("work"));
        record.parked = Some(rb_schema::session::ParkedCall {
            call_id: "c".into(),
            since: 1,
            generation: None,
        });
        app.store.save_durable(&record).await.unwrap();
        app.store.release(&record.id).await;
        app.record_handoff_continuation(4, Some("candidate exited: status 1"))
            .await
            .unwrap();
        let saved = app.store.peek(&record.id).await.unwrap();
        let ContentBlock::Reminder { text, .. } = &saved.messages[1].content[0] else {
            panic!("note")
        };
        assert!(text.contains("generation 4 rolled back") && text.contains("candidate exited"));
        assert!(!text.contains("completed"));
    }
}
