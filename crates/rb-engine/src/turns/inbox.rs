//! Each session's news: one epoch that moves whenever something reaches the
//! session that can end its `wait` or start a turn.
//!
//! The stores keep the truth: the input queue (steers and queued messages),
//! the note queue (wake notes and delegation messages), the run table and
//! its roster (a child's end). A store tells the inbox when it takes news
//! (`on_push`), and the inbox bumps the session's epoch and schedules it. A
//! producer only pushes. A `wait` watches the epoch and reads the truth again
//! each time it moves, so it never depends on an event that names the news.

use crate::Engine;
use crate::engine_ref::WeakEngine;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::watch;

/// Every session's news epoch.
#[derive(Default)]
pub(crate) struct Inbox {
    epochs: Mutex<HashMap<String, watch::Sender<u64>>>,
    /// The engine to schedule a session on, once one handed itself over.
    engine: OnceLock<WeakEngine>,
    /// The runtime it was handed over on: a store may take news on a thread
    /// with none, a script's VM.
    runtime: OnceLock<tokio::runtime::Handle>,
}

impl Inbox {
    /// Schedule sessions with news on `engine` from now on.
    pub(crate) fn adopt(&self, engine: &Arc<Engine>) {
        let _ = self.engine.get_or_init(|| WeakEngine::new(engine));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _ = self.runtime.get_or_init(|| handle);
        }
    }

    /// The runtime to start work on: the caller's, else the engine's.
    pub(crate) fn runtime(&self) -> Option<tokio::runtime::Handle> {
        tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.get().cloned())
    }

    fn sender(&self, session_id: &str) -> watch::Sender<u64> {
        self.epochs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_string())
            .or_insert_with(|| watch::channel(0).0)
            .clone()
    }

    /// News for `session_id`: its waits read the truth again, and it
    /// decides what starts next.
    pub(crate) fn news(&self, session_id: &str) {
        self.sender(session_id)
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        if let Some(engine) = self.engine.get().and_then(WeakEngine::upgrade) {
            engine.schedule(session_id);
        }
    }

    /// The epoch of `session_id`, to wait for its next news on.
    pub(crate) fn subscribe(&self, session_id: &str) -> watch::Receiver<u64> {
        self.sender(session_id).subscribe()
    }

    /// The hook a store of `session_id` calls when it takes news.
    pub(crate) fn hook(self: &Arc<Self>, session_id: &str) -> Arc<dyn Fn() + Send + Sync> {
        let inbox = self.clone();
        let session_id = session_id.to_string();
        Arc::new(move || inbox.news(&session_id))
    }

    /// Drop the epoch of a session that is gone. A wait still watching it
    /// hears no more news.
    fn forget(&self, session_id: &str) {
        self.epochs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    #[cfg(test)]
    fn knows(&self, session_id: &str) -> bool {
        self.epochs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(session_id)
    }
}

impl Engine {
    /// Drop all that waits for a session that is gone, a closed one or a
    /// child whose run ended: its input queue, its notes and wakes, its
    /// news epoch and a decision waiting to run. The files keep what
    /// waits on disk.
    pub(crate) fn forget_inbox(&self, session_id: &str) {
        self.loops.forget(session_id);
        self.peers.forget(session_id);
        self.inputs.forget(session_id);
        self.injects.forget(session_id);
        self.inbox.forget(session_id);
        self.turn_slots.unmark_scheduled(session_id);
    }

    /// Whether anything of the inbox of `session_id` is kept.
    #[cfg(test)]
    pub(crate) fn inbox_kept(&self, session_id: &str) -> bool {
        self.inputs.get(session_id).is_some()
            || self.injects.knows(session_id)
            || self.inbox.knows(session_id)
            || self.turn_slots.is_scheduled(session_id)
    }
}
