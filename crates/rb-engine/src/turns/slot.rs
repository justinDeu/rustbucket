//! Each session's turn slot: at most one turn, command, rewind, reload or
//! child run works on a session at a time.
//!
//! A [`TurnSlot`] is the only way to hold a slot. It holds the slot's cancel
//! token and the admission ([`Operation`]) a swap's drain waits for, and
//! letting go of it, by a call or a drop, removes both and schedules what
//! queued for the session meanwhile. No path frees one half and forgets the
//! other, or frees the slot and forgets to look at what waits.

use crate::Engine;
use crate::Operation;
use crate::engine_ref::WeakEngine;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;

/// Every session's slot, by session id.
#[derive(Default)]
pub(crate) struct TurnSlots {
    map: Mutex<HashMap<String, Entry>>,
    next: AtomicU64,
    /// Sessions with a decision of [`Engine::schedule`] waiting to run.
    scheduled: Mutex<HashSet<String>>,
}

struct Entry {
    /// Which claim holds the slot, so a guard never frees a later claim's.
    claim: u64,
    token: CancellationToken,
    /// `None` for a child run and a close, which admit nothing of their own.
    operation: Option<Operation>,
}

/// What holds a slot, and so what its release schedules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotKind {
    /// A turn, a command, a rewind or a reload of a session.
    Turn,
    /// A child agent's run: the run takes its own queue between turns.
    Child,
    /// A session that closes holds its slot to the end, and its release
    /// schedules nothing.
    Close,
}

impl TurnSlots {
    /// The map, locked: what is checked and claimed under it changes
    /// together with the slot.
    pub(crate) fn lock(self: &Arc<Self>) -> SlotLock<'_> {
        SlotLock {
            slots: self,
            map: self.map.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    pub(crate) fn is_held(&self, session_id: &str) -> bool {
        self.map().contains_key(session_id)
    }

    /// The token of the slot's holder.
    pub(crate) fn token(&self, session_id: &str) -> Option<CancellationToken> {
        self.map().get(session_id).map(|entry| entry.token.clone())
    }

    /// The sessions whose slot is held.
    pub(crate) fn ids(&self) -> Vec<String> {
        self.map().keys().cloned().collect()
    }

    /// The tokens of every holder.
    pub(crate) fn tokens(&self) -> Vec<CancellationToken> {
        self.map()
            .values()
            .map(|entry| entry.token.clone())
            .collect()
    }

    pub(crate) fn len(&self) -> usize {
        self.map().len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.map().is_empty()
    }

    /// Hold `session_id`'s slot with `token` and no guard: for tests that
    /// stand in for a turn.
    pub(crate) fn hold_raw(&self, session_id: &str, token: CancellationToken) {
        let claim = self.next.fetch_add(1, Ordering::Relaxed);
        let old = self.map().insert(
            session_id.to_string(),
            Entry {
                claim,
                token,
                operation: None,
            },
        );
        drop(old);
    }

    /// Take `session_id`'s slot away from whoever holds it, scheduling
    /// nothing: for tests that stand in for a turn.
    pub(crate) fn free_raw(&self, session_id: &str) -> Option<CancellationToken> {
        let entry = self.map().remove(session_id)?;
        Some(entry.token.clone())
    }

    /// Note that a decision for `session_id` waits. False when one waits
    /// already.
    pub(crate) fn mark_scheduled(&self, session_id: &str) -> bool {
        self.scheduled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string())
    }

    #[cfg(test)]
    pub(crate) fn is_scheduled(&self, session_id: &str) -> bool {
        self.scheduled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(session_id)
    }

    pub(crate) fn unmark_scheduled(&self, session_id: &str) {
        self.scheduled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    fn map(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Remove `claim`'s entry, if it still holds the slot.
    fn remove(map: &mut HashMap<String, Entry>, session_id: &str, claim: u64) -> Option<Entry> {
        if map
            .get(session_id)
            .is_some_and(|entry| entry.claim == claim)
        {
            map.remove(session_id)
        } else {
            None
        }
    }
}

/// The slot map, locked. Hold it only across work that does not wait.
pub(crate) struct SlotLock<'a> {
    slots: &'a Arc<TurnSlots>,
    map: MutexGuard<'a, HashMap<String, Entry>>,
}

impl SlotLock<'_> {
    /// The token of the slot's holder.
    pub(crate) fn token(&self, session_id: &str) -> Option<&CancellationToken> {
        self.map.get(session_id).map(|entry| &entry.token)
    }

    /// Claim `session_id`'s slot, or `None` when it is held.
    pub(crate) fn claim(
        &mut self,
        engine: &Arc<Engine>,
        session_id: &str,
        kind: SlotKind,
        token: CancellationToken,
        operation: Option<Operation>,
    ) -> Option<TurnSlot> {
        self.claim_with(WeakEngine::new(engine), session_id, kind, token, operation)
    }

    /// [`SlotLock::claim`] for a close, which schedules nothing after.
    pub(crate) fn claim_for_close(&mut self, session_id: &str) -> Option<TurnSlot> {
        let token = CancellationToken::new();
        token.cancel();
        self.claim_with(
            WeakEngine::default(),
            session_id,
            SlotKind::Close,
            token,
            None,
        )
    }

    fn claim_with(
        &mut self,
        engine: WeakEngine,
        session_id: &str,
        kind: SlotKind,
        token: CancellationToken,
        operation: Option<Operation>,
    ) -> Option<TurnSlot> {
        if self.map.contains_key(session_id) {
            return None;
        }
        let claim = self.slots.next.fetch_add(1, Ordering::Relaxed);
        self.map.insert(
            session_id.to_string(),
            Entry {
                claim,
                token: token.clone(),
                operation,
            },
        );
        Some(TurnSlot {
            slots: self.slots.clone(),
            engine,
            session_id: session_id.to_string(),
            claim,
            token,
            kind,
            held: true,
        })
    }
}

/// A held turn slot. Dropping it releases the slot, as
/// [`TurnSlot::release`] does.
#[must_use = "a slot dropped at once frees the session again"]
pub struct TurnSlot {
    slots: Arc<TurnSlots>,
    engine: WeakEngine,
    session_id: String,
    claim: u64,
    token: CancellationToken,
    kind: SlotKind,
    held: bool,
}

impl std::fmt::Debug for TurnSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnSlot")
            .field("session_id", &self.session_id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl TurnSlot {
    /// The cancel token of the work that holds the slot.
    pub fn token(&self) -> &CancellationToken {
        &self.token
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Free the slot and its admission, and schedule what waits for the
    /// session.
    pub fn release(self) {
        drop(self);
    }

    /// Free the slot now and keep its admission until the returned handle
    /// drops, which then schedules what waits. A turn frees its slot before
    /// it announces its end, and starts nothing before the end is told.
    pub(crate) fn vacate(mut self) -> Vacated {
        self.held = false;
        let entry = TurnSlots::remove(&mut self.slots.map(), &self.session_id, self.claim);
        Vacated {
            engine: std::mem::take(&mut self.engine),
            session_id: std::mem::take(&mut self.session_id),
            kind: self.kind,
            operation: entry.and_then(|entry| entry.operation),
        }
    }

    /// Give the work that holds the slot a new token, under `lock`: a child
    /// run's next turn.
    pub(crate) fn renew_in(&mut self, lock: &mut SlotLock<'_>, token: CancellationToken) {
        if let Some(entry) = lock.map.get_mut(&self.session_id)
            && entry.claim == self.claim
        {
            entry.token = token.clone();
        }
        self.token = token;
    }

    /// Free the slot under `lock`, which the caller holds for what must
    /// change with it.
    pub(crate) fn release_in(mut self, lock: &mut SlotLock<'_>) {
        self.held = false;
        let entry = TurnSlots::remove(&mut lock.map, &self.session_id, self.claim);
        let vacated = Vacated {
            engine: std::mem::take(&mut self.engine),
            session_id: std::mem::take(&mut self.session_id),
            kind: self.kind,
            operation: entry.and_then(|entry| entry.operation),
        };
        drop(vacated);
    }
}

impl Drop for TurnSlot {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        let entry = TurnSlots::remove(&mut self.slots.map(), &self.session_id, self.claim);
        drop(Vacated {
            engine: std::mem::take(&mut self.engine),
            session_id: std::mem::take(&mut self.session_id),
            kind: self.kind,
            operation: entry.and_then(|entry| entry.operation),
        });
    }
}

/// A slot freed whose holder still finishes up. Dropping it schedules what
/// waits for the session, then lets go of the admission.
#[must_use = "dropping it at once schedules the session's next work"]
pub(crate) struct Vacated {
    engine: WeakEngine,
    session_id: String,
    kind: SlotKind,
    operation: Option<Operation>,
}

impl Drop for Vacated {
    fn drop(&mut self) {
        if self.kind != SlotKind::Close
            && let Some(engine) = self.engine.upgrade()
        {
            engine.schedule(&self.session_id);
        }
        drop(self.operation.take());
    }
}

#[cfg(test)]
#[path = "slot_tests.rs"]
mod tests;
