//! A mailbox belongs to exactly one existing child run, never to its turn slot.
use crate::Engine;
use crate::SessionRuntime;
use crate::bus::SessionBus;
use anyhow::Result;
use anyhow::anyhow;
use rb_agent::inject::{SteerMessage, SteerQueue};
use rb_agent::session::SessionLog;
use rb_agent::session::SessionRecord;
use rb_ipc::ChildSteerStatus as Status;
use rb_ipc::ServerEvent;
use rb_schema::transcript::ContentBlock;
use rb_schema::transcript::TranscriptMessage;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use tokio::sync::Mutex;

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    action_id: String,
    message: String,
    message_id: String,
    client_id: u64,
    status: Status,
}

#[derive(Default)]
struct State {
    closed: bool,
    entries: Vec<Entry>,
}

pub(crate) struct Mailbox {
    engine: crate::engine_ref::WeakEngine,
    child: Weak<SessionRuntime>,
    parent: Weak<SessionRuntime>,
    parent_id: String,
    child_id: String,
    bus: Arc<SessionBus>,
    path: PathBuf,
    state: Mutex<State>,
    #[cfg(test)]
    admission_barrier:
        std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<std::sync::Barrier>)>>,
}

impl std::fmt::Debug for Mailbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildMailbox")
            .field("child", &self.child_id)
            .finish()
    }
}

impl Mailbox {
    fn receipt(&self, entry: &Entry, status: Status) -> ServerEvent {
        ServerEvent::ChildSteerReceipt {
            parent_id: self.parent_id.clone(),
            child_id: self.child_id.clone(),
            action_id: entry.action_id.clone(),
            status,
        }
    }

    // Atomic replacement plus fsync: admission is never acknowledged on a
    // best-effort save. Terminal entries are the journal, not a removed queue.
    fn persist(&self, entries: &[Entry]) -> Result<()> {
        use std::io::Write;
        #[cfg(test)]
        if let Some((entered, release)) = self.admission_barrier.lock().unwrap().take() {
            entered.notify_one();
            release.wait();
        }
        let dir = self
            .path
            .parent()
            .ok_or_else(|| anyhow!("missing mailbox directory"))?;
        std::fs::create_dir_all(dir)?;
        let tmp = self.path.with_extension("tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec(entries)?)?;
        file.sync_all()?;
        std::fs::rename(tmp, &self.path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    fn live(&self, runtimes: &HashMap<String, Arc<SessionRuntime>>) -> bool {
        let Some(child) = self.child.upgrade() else {
            return false;
        };
        let Some(parent) = self.parent.upgrade() else {
            return false;
        };
        runtimes
            .get(&self.child_id)
            .is_some_and(|r| Arc::ptr_eq(r, &child))
            && runtimes
                .get(&self.parent_id)
                .is_some_and(|r| Arc::ptr_eq(r, &parent))
            && child.ancestor_ids.contains(&self.parent_id)
            && child
                .ancestor_ids
                .iter()
                .all(|id| runtimes.contains_key(id))
    }

    pub(crate) async fn close(&self, session: &SessionRecord) -> Result<()> {
        let mut state = self.state.lock().await;
        state.closed = true;
        let result = self.close_locked(session, &mut state).await;
        // Even a failed terminal save must not retain a run (or its parent bus).
        // Recovery reconciles the bounded journal against the durable transcript.
        if let Some(engine) = self.engine.upgrade() {
            let mut mailboxes = engine.child_mailboxes.lock().await;
            if mailboxes
                .get(&self.child_id)
                .is_some_and(|mailbox| std::ptr::eq(mailbox.as_ref(), self))
            {
                mailboxes.remove(&self.child_id);
            }
        }
        result
    }

    async fn close_locked(&self, session: &SessionRecord, state: &mut State) -> Result<()> {
        // A failed save can have appended before its durability fence failed.
        // Never terminalize from the turn's potentially older in-memory record.
        let durable;
        let session = if let Some(engine) = self.engine.upgrade() {
            durable = engine.store.load(&self.child_id).await?;
            SessionLog::save_durable(engine.store.as_ref(), &durable).await?;
            &durable
        } else {
            session // Receipt recovery already loaded and fenced this record.
        };
        let mut next = state.entries.clone();
        for entry in &mut next {
            if entry.status == Status::Pending {
                entry.status = if session.messages.iter().any(|m| m.id == entry.message_id) {
                    Status::Delivered
                } else {
                    Status::Cancelled
                };
            }
        }
        self.persist(&next)?;
        for (old, new) in state.entries.iter().zip(&next) {
            if old.status != new.status {
                self.bus.send(self.receipt(new, new.status));
            }
        }
        state.entries = next;
        Ok(())
    }
}

#[async_trait::async_trait]
impl SteerQueue for Mailbox {
    fn pending(&self) -> Vec<SteerMessage> {
        Vec::new()
    }
    fn delivered(&self, _: &[String]) {}
    fn has_pending(&self) -> bool {
        self.state.try_lock().map_or(true, |s| {
            !s.closed && s.entries.iter().any(|e| e.status == Status::Pending)
        })
    }

    async fn commit_context(
        &self,
        session: &mut SessionRecord,
        store: &dyn SessionLog,
    ) -> Result<Option<Vec<TranscriptMessage>>> {
        let mut state = self.state.lock().await;
        if state.closed {
            return Ok(Some(Vec::new()));
        }
        let engine = self
            .engine
            .upgrade()
            .ok_or_else(|| anyhow!("engine unavailable"))?;
        // Registry replacement/removal cannot cross this transaction. Ownership
        // validation is its linearization point; a later detach affects the next
        // transaction, not a save already in progress.
        let runtimes = engine.sessions.runtimes().await;
        let live =
            self.live(&runtimes) && engine.spawns.is_live_child(&self.child_id, &self.parent_id);
        let mut next = state.entries.clone();
        let mut candidate = session.clone();
        let mut added = Vec::new();
        for entry in &mut next {
            if entry.status != Status::Pending {
                continue;
            }
            if candidate.messages.iter().any(|m| m.id == entry.message_id) {
                entry.status = Status::Delivered;
                continue;
            }
            if !live || !self.bus.is_input_owner(entry.client_id) {
                entry.status = Status::Cancelled;
                continue;
            }
            let message = SteerMessage {
                message_id: entry.message_id.clone(),
                content: vec![ContentBlock::Text {
                    text: entry.message.clone(),
                }],
                owner_text: None,
            }
            .into_transcript();
            candidate.messages.push(message.clone());
            added.push(message);
            entry.status = Status::Delivered;
        }
        if !added.is_empty() {
            candidate.touch();
            store.save_durable(&candidate).await?;
            *session = candidate;
        }
        // If this fails, entries remain pending and transcript ids reconcile on
        // retry. Never remove pending before the transcript and receipt journal.
        self.persist(&next)?;
        for (old, new) in state.entries.iter().zip(&next) {
            if old.status != new.status {
                self.bus.send(self.receipt(new, new.status));
            }
        }
        state.entries = next;
        Ok(Some(added))
    }
}

/// Where a child's run takes the messages that join it: the parent's
/// `ChildSteer` mailbox, then the steers the tree's owner sent the child's
/// own session as any session takes them (`SubmitInput`, delivery steer).
#[derive(Debug)]
pub(crate) struct ChildSteers {
    pub(crate) mailbox: Arc<Mailbox>,
    pub(crate) owner: Arc<crate::turns::queue::SteerView>,
}

#[async_trait::async_trait]
impl SteerQueue for ChildSteers {
    fn pending(&self) -> Vec<SteerMessage> {
        Vec::new()
    }
    fn delivered(&self, _: &[String]) {}
    fn has_pending(&self) -> bool {
        self.mailbox.has_pending() || self.owner.has_pending()
    }

    async fn commit_context(
        &self,
        session: &mut SessionRecord,
        store: &dyn SessionLog,
    ) -> Result<Option<Vec<TranscriptMessage>>> {
        let mut added = self
            .mailbox
            .commit_context(session, store)
            .await?
            .unwrap_or_default();
        // The owner's steers, as the delivery point takes any session's:
        // the user's own words after the pending tail, forgotten by the
        // queue only once the saved transcript holds them.
        let pending = self.owner.pending();
        if pending.is_empty() {
            return Ok(Some(added));
        }
        let mut ids = Vec::with_capacity(pending.len());
        let mut owned = Vec::new();
        for steer in pending {
            ids.push(steer.message_id.clone());
            if session.messages.iter().any(|m| m.id == steer.message_id) {
                continue;
            }
            if let Some(text) = &steer.owner_text {
                session.owner_inputs.push(rb_schema::session::OwnerInput {
                    message_id: steer.message_id.clone(),
                    text: text.clone(),
                });
            }
            let message = steer.into_transcript();
            session.messages.push(message.clone());
            owned.push(message);
        }
        if !owned.is_empty() {
            session.touch();
            store.save(session).await?;
        }
        self.owner.delivered(&ids);
        added.extend(owned);
        Ok(Some(added))
    }
}

impl Engine {
    pub(crate) async fn child_mailbox(
        self: &Arc<Self>,
        child_id: &str,
        parent_id: &str,
        child: &Arc<SessionRuntime>,
    ) -> Result<Arc<Mailbox>> {
        let parent = self
            .get_runtime(parent_id)
            .await
            .ok_or_else(|| anyhow!("parent unavailable"))?;
        let bus = self
            .get_bus(parent_id)
            .await
            .ok_or_else(|| anyhow!("parent bus unavailable"))?;
        let mailbox = Arc::new(Mailbox {
            engine: crate::engine_ref::WeakEngine::new(self),
            child: Arc::downgrade(child),
            parent: Arc::downgrade(&parent),
            parent_id: parent_id.into(),
            child_id: child_id.into(),
            bus,
            path: self
                .store
                .queue_path(child_id)
                .with_file_name("child-steering.json"),
            state: Mutex::new(State::default()),
            #[cfg(test)]
            admission_barrier: std::sync::Mutex::new(None),
        });
        self.child_mailboxes
            .lock()
            .await
            .insert(child_id.into(), mailbox.clone());
        Ok(mailbox)
    }

    /// Only the attached direct parent's current input owner may steer this run.
    /// A child mailbox never claims a turn slot or changes Auto authority.
    pub async fn child_steer(
        &self,
        parent_id: &str,
        child_id: &str,
        client_id: u64,
        action_id: String,
        message: String,
    ) -> Result<Vec<ServerEvent>> {
        anyhow::ensure!(
            !action_id.is_empty() && action_id.len() <= 128,
            "invalid action id"
        );
        anyhow::ensure!(
            !message.trim().is_empty() && message.len() <= 16 * 1024,
            "message must be 1..16384 bytes"
        );
        let bus = self
            .get_bus(parent_id)
            .await
            .ok_or_else(|| anyhow!("parent unavailable"))?;
        anyhow::ensure!(
            bus.is_input_owner(client_id),
            "parent input ownership required"
        );
        let mailbox = {
            let mailboxes = self.child_mailboxes.lock().await;
            if let Some(mailbox) = mailboxes.get(child_id) {
                mailbox.clone()
            } else {
                // Receipt recovery only: persisted lineage never admits input.
                // Interrupted children are not resumed or replaced.
                let record = self.store.load(child_id).await?;
                anyhow::ensure!(
                    record.parent_id.as_deref() == Some(parent_id),
                    "not this parent's child"
                );
                let path = self
                    .store
                    .queue_path(child_id)
                    .with_file_name("child-steering.json");
                // Bound allocation before parsing, including JSON escaping overhead.
                use tokio::io::AsyncReadExt;
                let mut bytes = Vec::new();
                tokio::fs::File::open(&path)
                    .await?
                    .take(8 * 1024 * 1024 + 1)
                    .read_to_end(&mut bytes)
                    .await?;
                anyhow::ensure!(bytes.len() <= 8 * 1024 * 1024, "child journal too large");
                let entries: Vec<Entry> = serde_json::from_slice(&bytes)?;
                let mut actions = std::collections::HashSet::new();
                let mut messages = std::collections::HashSet::new();
                anyhow::ensure!(
                    entries.len() <= 512
                        && entries.iter().map(|e| e.message.len()).sum::<usize>() <= 1024 * 1024
                        && entries.iter().all(|e| {
                            !e.action_id.is_empty()
                                && e.action_id.len() <= 128
                                && !e.message.trim().is_empty()
                                && e.message.len() <= 16 * 1024
                                && uuid::Uuid::parse_str(&e.message_id).is_ok()
                                && e.status != Status::Accepted
                                && actions.insert(&e.action_id)
                                && messages.insert(&e.message_id)
                        }),
                    "invalid child journal"
                );
                SessionLog::save_durable(self.store.as_ref(), &record).await?;
                let mailbox = Arc::new(Mailbox {
                    engine: crate::engine_ref::WeakEngine::default(),
                    child: Weak::new(),
                    parent: Weak::new(),
                    parent_id: parent_id.into(),
                    child_id: child_id.into(),
                    bus: bus.clone(),
                    path,
                    #[cfg(test)]
                    admission_barrier: std::sync::Mutex::new(None),
                    state: Mutex::new(State {
                        closed: true,
                        entries,
                    }),
                });
                mailbox.close(&record).await?;
                mailbox
            }
        };
        let mut state = mailbox.state.lock().await;
        let runtimes = self.sessions.runtimes().await;
        anyhow::ensure!(
            mailbox.parent_id == parent_id
                && bus.is_input_owner(client_id)
                && (state.closed || Arc::ptr_eq(&mailbox.bus, &bus)),
            "parent input ownership required"
        );
        if state.closed && state.entries.iter().any(|e| e.status == Status::Pending) {
            let record = self.store.load(child_id).await?;
            SessionLog::save_durable(self.store.as_ref(), &record).await?;
            let mut next = state.entries.clone();
            for entry in &mut next {
                if entry.status == Status::Pending {
                    entry.status = if record.messages.iter().any(|m| m.id == entry.message_id) {
                        Status::Delivered
                    } else {
                        Status::Cancelled
                    };
                }
            }
            mailbox.persist(&next)?;
            state.entries = next;
        }
        if let Some(entry) = state.entries.iter().find(|e| e.action_id == action_id) {
            anyhow::ensure!(entry.message == message, "action id conflict");
            return Ok(vec![mailbox.receipt(entry, entry.status)]);
        }
        anyhow::ensure!(
            !state.closed
                && mailbox.live(&runtimes)
                && self.spawns.is_live_child(child_id, parent_id),
            "child is no longer live"
        );
        anyhow::ensure!(
            state.entries.len() < 512
                && state.entries.iter().map(|e| e.message.len()).sum::<usize>() + message.len()
                    <= 1024 * 1024,
            "child mailbox full"
        );
        let entry = Entry {
            action_id,
            message,
            message_id: uuid::Uuid::new_v4().to_string(),
            client_id,
            status: Status::Pending,
        };
        let mut next = state.entries.clone();
        next.push(entry.clone());
        mailbox.persist(&next)?;
        state.entries = next;
        Ok(vec![mailbox.receipt(&entry, Status::Accepted)])
    }
}

#[cfg(test)]
mod tests;
