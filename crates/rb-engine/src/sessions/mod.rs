//! The session subsystem: the sessions live in the daemon and what each one
//! holds while it is live. That is its record, its permission runtime, its
//! event bus, what opened it, and the lock and revision that order its mode
//! changes.
//!
//! [`Sessions`] owns the maps behind private fields. A session is live from
//! the open that inserts it to the close that removes it. Callers read a map
//! through a [`Live`] view, which keeps the map's read lock for as long as
//! the caller holds it, and change the maps only through the methods here.
//! Opening, attaching to and closing a session also need the store, the
//! providers and the hooks, so those stay `Engine` methods in
//! `session_ops/`, and the open path is `session_ops/open.rs`.
//!
//! Lock order: a caller that holds two views takes `runtimes` before
//! `buses` (`watch_child`). Nothing here takes a map's lock while holding
//! another, except the lineage checks, which follow that order.

use crate::SessionRuntime;
use crate::bus::{SessionBus, Writer};
use anyhow::{Result, anyhow};
use rb_agent::host::SessionHandle;
use rb_schema::session::SessionOrigin;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;
use tokio::sync::{RwLock, RwLockReadGuard};

/// One of the maps of live sessions, read-locked until it drops.
pub(crate) struct Live<'a, T>(RwLockReadGuard<'a, HashMap<String, T>>);

impl<T> Deref for Live<'_, T> {
    type Target = HashMap<String, T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// The live sessions. See the module docs. Each map keeps its own lock, so
/// two requests on different sessions never wait on one another.
///
/// Held as `Arc<Sessions>` in `Engine`, so a turn's gate and a child's
/// lineage check keep a cheap handle without the engine.
pub(crate) struct Sessions {
    /// Each live session's record. The turn that runs holds its mutex.
    records: RwLock<HashMap<String, SessionHandle>>,
    /// Each live session's permission runtime: its Lua VM and active mode.
    /// Editing `init.lua` takes effect at the next open or `/reload`, which
    /// replaces the entry.
    runtimes: RwLock<HashMap<String, Arc<SessionRuntime>>>,
    /// One bus per live session. Every client attached to the session (the
    /// TUI, `rustbucket attach`, a headless run) is a writer on it.
    buses: RwLock<HashMap<String, Arc<SessionBus>>>,
    /// What opened each session, for `session.opened` and the origin of its
    /// turns in `turn.finished`.
    origins: std::sync::Mutex<HashMap<String, SessionOrigin>>,
    /// Orders mode changes with runtime replacement, independently of the
    /// turn's record.
    mode_locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Effective mode publication order, not the saved preference. Kept across
    /// close and reopen so delayed events cannot reuse a revision.
    mode_revisions: std::sync::Mutex<HashMap<String, u64>>,
    mode_incarnation: String,
    /// The input owners of the daemon before a handoff, until their
    /// deadline. A bus made for one of these sessions reserves its input for
    /// that instance. See [`crate::handoff_owners`].
    handoff_owners: std::sync::Mutex<HandoffOwners>,
    /// The self-dev rights of each live session that has them, mirrored from
    /// its record, so a tool reads them while the turn holds the record.
    selfdev: std::sync::Mutex<HashMap<String, rb_schema::session::SelfDevGrant>>,
    /// The sessions the daemon before a handoff had unlocked (`--dangerous`),
    /// until each opens once here. The unlock is the launch's, never in the
    /// session record, so a swap carries it in memory.
    handoff_unlocks: std::sync::Mutex<HandoffUnlocks>,
    /// The sessions a close is taking down now, each with the signal that it
    /// is done. An open, an attach or a status of one waits for it, so none
    /// lands on a session the close then removes.
    closing: std::sync::Mutex<HashMap<String, Arc<tokio::sync::watch::Sender<bool>>>>,
}

/// A close in progress, from [`Sessions::begin_closing`]. Dropping it says
/// the close is over.
pub(crate) struct ClosingMark {
    sessions: Arc<Sessions>,
    id: String,
    done: Arc<tokio::sync::watch::Sender<bool>>,
}

impl Drop for ClosingMark {
    fn drop(&mut self) {
        let mut closing = self
            .sessions
            .closing
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if closing
            .get(&self.id)
            .is_some_and(|done| Arc::ptr_eq(done, &self.done))
        {
            closing.remove(&self.id);
        }
        self.done.send_replace(true);
    }
}

/// The unlocks a handoff left, until their deadline.
#[derive(Default)]
struct HandoffUnlocks {
    ids: std::collections::HashSet<String>,
    until: Option<std::time::Instant>,
}

/// Instances waiting to reclaim their sessions' input, by session id.
#[derive(Default)]
struct HandoffOwners {
    instances: HashMap<String, String>,
    until: Option<std::time::Instant>,
}

impl Sessions {
    pub(crate) fn new() -> Self {
        Self {
            records: RwLock::default(),
            runtimes: RwLock::default(),
            buses: RwLock::default(),
            origins: std::sync::Mutex::default(),
            mode_locks: std::sync::Mutex::default(),
            mode_revisions: std::sync::Mutex::default(),
            mode_incarnation: uuid::Uuid::new_v4().to_string(),
            handoff_owners: std::sync::Mutex::default(),
            selfdev: std::sync::Mutex::default(),
            handoff_unlocks: std::sync::Mutex::default(),
            closing: std::sync::Mutex::default(),
        }
    }

    /// Mark `id` as closing until the mark drops. `None` when a close of it
    /// is in progress already.
    pub(crate) fn begin_closing(self: &Arc<Self>, id: &str) -> Option<ClosingMark> {
        let mut closing = self.closing.lock().unwrap_or_else(|e| e.into_inner());
        if closing.contains_key(id) {
            return None;
        }
        let done = Arc::new(tokio::sync::watch::Sender::new(false));
        closing.insert(id.to_string(), done.clone());
        Some(ClosingMark {
            sessions: self.clone(),
            id: id.to_string(),
            done,
        })
    }

    /// Whether a close of `id` is in progress.
    pub(crate) fn is_closing(&self, id: &str) -> bool {
        self.closing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(id)
    }

    /// Wait until no close of `id` is in progress.
    pub(crate) async fn closed(&self, id: &str) {
        let done = self
            .closing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|done| done.subscribe());
        if let Some(mut done) = done {
            let _ = done.wait_for(|done| *done).await;
        }
    }

    /// Remember the sessions the previous daemon had unlocked, for
    /// `window`: an owner who comes back later asks for the unlock again.
    pub(crate) fn hold_handoff_unlocks(
        &self,
        ids: impl IntoIterator<Item = String>,
        window: std::time::Duration,
    ) {
        *self
            .handoff_unlocks
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = HandoffUnlocks {
            ids: ids.into_iter().collect(),
            until: Some(std::time::Instant::now() + window),
        };
    }

    /// Whether session `id` was unlocked before the handoff, and the
    /// deadline has not passed. Asked once, at its first open here: the
    /// entry goes, and the runtime keeps the unlock. Past the deadline every
    /// entry goes.
    pub(crate) fn take_handoff_unlock(&self, id: &str) -> bool {
        let mut held = self
            .handoff_unlocks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if held
            .until
            .is_none_or(|until| std::time::Instant::now() >= until)
        {
            *held = HandoffUnlocks::default();
            return false;
        }
        held.ids.remove(id)
    }

    /// The self-dev rights of live session `id`.
    pub(crate) fn selfdev(&self, id: &str) -> Option<rb_schema::session::SelfDevGrant> {
        self.selfdev
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    /// Mirror live session `id`'s self-dev rights.
    pub(crate) fn set_selfdev(&self, id: &str, grant: Option<rb_schema::session::SelfDevGrant>) {
        let mut map = self.selfdev.lock().unwrap_or_else(|e| e.into_inner());
        match grant {
            Some(grant) => {
                map.insert(id.to_string(), grant);
            }
            None => {
                map.remove(id);
            }
        }
    }

    /// Keep each session's input for its instance until `until`. Buses made
    /// from now on pick it up as they are inserted, and the caller applies
    /// it to the ones that exist with [`Sessions::reserve_owners_of`].
    pub(crate) fn hold_handoff_owners(
        &self,
        instances: HashMap<String, String>,
        until: std::time::Instant,
    ) {
        *self
            .handoff_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = HandoffOwners {
            instances,
            until: Some(until),
        };
    }

    /// Reserve `bus`'s input for the instance held for session `id`, once:
    /// the entry goes, so a later reopen of the session starts from the
    /// first-attacher rule again.
    fn reserve_held_owner(&self, id: &str, bus: &SessionBus) {
        let mut held = self
            .handoff_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(until) = held
            .until
            .filter(|until| *until > std::time::Instant::now())
        else {
            // Past the deadline nothing is owed to anyone.
            *held = HandoffOwners::default();
            return;
        };
        if let Some(instance) = held.instances.remove(id) {
            bus.reserve_owner(instance, until);
        }
    }

    /// [`Sessions::reserve_held_owner`] for every bus in `buses`.
    pub(crate) fn reserve_owners_of(&self, buses: &HashMap<String, Arc<SessionBus>>) {
        for (id, bus) in buses {
            self.reserve_held_owner(id, bus);
        }
    }

    // Records.

    pub(crate) async fn record(&self, id: &str) -> Option<SessionHandle> {
        self.records.read().await.get(id).cloned()
    }

    pub(crate) async fn records(&self) -> Live<'_, SessionHandle> {
        Live(self.records.read().await)
    }

    pub(crate) fn try_records(&self) -> Option<Live<'_, SessionHandle>> {
        self.records.try_read().ok().map(Live)
    }

    pub(crate) async fn insert_record(&self, id: String, record: SessionHandle) {
        self.records.write().await.insert(id, record);
    }

    pub(crate) async fn remove_record(&self, id: &str) -> Option<SessionHandle> {
        self.set_selfdev(id, None);
        self.records.write().await.remove(id)
    }

    // Runtimes.

    pub(crate) async fn runtime(&self, id: &str) -> Option<Arc<SessionRuntime>> {
        self.runtimes.read().await.get(id).cloned()
    }

    pub(crate) async fn runtimes(&self) -> Live<'_, Arc<SessionRuntime>> {
        Live(self.runtimes.read().await)
    }

    /// The runtimes, or `None` while a writer holds them. For callers that
    /// must not wait: a tool gate, a sync binding.
    pub(crate) fn try_runtimes(&self) -> Option<Live<'_, Arc<SessionRuntime>>> {
        self.runtimes.try_read().ok().map(Live)
    }

    /// Make `runtime` the session's, and return the one it replaced.
    pub(crate) async fn insert_runtime(
        &self,
        id: String,
        runtime: Arc<SessionRuntime>,
    ) -> Option<Arc<SessionRuntime>> {
        let mut runtimes = self.runtimes.write().await;
        let replaced = runtimes.insert(id, runtime.clone());
        // Retired before the guard drops. The same runtime put back is not
        // a replacement.
        if let Some(old) = &replaced
            && !Arc::ptr_eq(old, &runtime)
        {
            old.retire();
        }
        replaced
    }

    /// The registry's write lock, held by a test to stand for a writer.
    #[cfg(test)]
    pub(crate) async fn runtimes_write_for_test(
        &self,
    ) -> tokio::sync::RwLockWriteGuard<'_, HashMap<String, Arc<SessionRuntime>>> {
        self.runtimes.write().await
    }

    /// Put `runtime` in the session's place, with `with_it` run under the same
    /// lock, only if the session still holds `expected`, the runtime being
    /// replaced. `None` when it does not: the
    /// session closed, or another rebuild got there first.
    pub(crate) async fn publish_runtime_if(
        &self,
        id: &str,
        expected: &Arc<SessionRuntime>,
        runtime: Arc<SessionRuntime>,
        with_it: impl FnOnce(),
    ) -> Option<Arc<SessionRuntime>> {
        let mut runtimes = self.runtimes.write().await;
        if !runtimes
            .get(id)
            .is_some_and(|held| Arc::ptr_eq(held, expected))
        {
            return None;
        }
        let replaced = runtimes.insert(id.to_string(), runtime.clone());
        if let Some(old) = &replaced
            && !Arc::ptr_eq(old, &runtime)
        {
            old.retire();
        }
        with_it();
        replaced
    }

    pub(crate) async fn remove_runtime(&self, id: &str) -> Option<Arc<SessionRuntime>> {
        let mut runtimes = self.runtimes.write().await;
        let removed = runtimes.remove(id);
        if let Some(old) = &removed {
            old.retire();
        }
        removed
    }

    /// Remove the session's runtime and run `then` on it before the lock
    /// goes.
    pub(crate) async fn remove_runtime_and(&self, id: &str, then: impl FnOnce(&SessionRuntime)) {
        let mut runtimes = self.runtimes.write().await;
        if let Some(runtime) = runtimes.remove(id) {
            runtime.retire();
            then(&runtime);
        }
    }

    // Buses.

    pub(crate) async fn bus(&self, id: &str) -> Option<Arc<SessionBus>> {
        self.buses.read().await.get(id).cloned()
    }

    pub(crate) async fn buses(&self) -> Live<'_, Arc<SessionBus>> {
        Live(self.buses.read().await)
    }

    /// The buses, or `None` while a writer holds them.
    pub(crate) fn try_buses(&self) -> Option<Live<'_, Arc<SessionBus>>> {
        self.buses.try_read().ok().map(Live)
    }

    pub(crate) async fn insert_bus(&self, id: String, bus: Arc<SessionBus>) {
        let mut buses = self.buses.write().await;
        self.reserve_held_owner(&id, &bus);
        buses.insert(id, bus);
    }

    /// The session's bus, made by `make` when it has none: a reopen keeps
    /// the bus its clients are attached to.
    pub(crate) async fn bus_or_insert_with(
        &self,
        id: &str,
        make: impl FnOnce() -> Arc<SessionBus>,
    ) -> Arc<SessionBus> {
        match self.buses.write().await.entry(id.to_string()) {
            std::collections::hash_map::Entry::Occupied(bus) => bus.get().clone(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let bus = make();
                self.reserve_held_owner(id, &bus);
                slot.insert(bus).clone()
            }
        }
    }

    pub(crate) async fn remove_bus(&self, id: &str) -> Option<Arc<SessionBus>> {
        self.buses.write().await.remove(id)
    }

    /// Remove the session's bus and run `then` on it before the lock goes:
    /// no reader of [`Sessions::buses`] sees the bus gone and `then` not
    /// done.
    pub(crate) async fn remove_bus_and(&self, id: &str, then: impl FnOnce(&SessionBus)) {
        let mut buses = self.buses.write().await;
        if let Some(bus) = buses.remove(id) {
            then(&bus);
        }
    }

    // Origins.

    /// Remember what opened `id`.
    pub(crate) fn note_origin(&self, id: &str, origin: SessionOrigin) {
        self.origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), origin);
    }

    /// Forget a session's origin when it closes.
    pub(crate) fn forget_origin(&self, id: &str) {
        self.origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    /// What opened `id`, `Client` for a session with no note.
    pub(crate) fn origin(&self, id: &str) -> SessionOrigin {
        self.origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .copied()
            .unwrap_or_default()
    }

    // Modes.

    pub(crate) fn mode_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.mode_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    /// Call while holding this session's mode lifecycle lock.
    pub(crate) fn next_mode_stamp(&self, id: &str) -> rb_ipc::ModeStamp {
        let mut revisions = self
            .mode_revisions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let revision = revisions.entry(id.to_string()).or_default();
        *revision = revision.checked_add(1).expect("mode revision exhausted");
        rb_ipc::ModeStamp {
            incarnation: self.mode_incarnation.clone(),
            revision: *revision,
        }
    }

    /// Read without advancing publication order, under the mode lifecycle lock.
    pub(crate) fn mode_stamp(&self, id: &str) -> rb_ipc::ModeStamp {
        let revisions = self
            .mode_revisions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        rb_ipc::ModeStamp {
            incarnation: self.mode_incarnation.clone(),
            revision: revisions.get(id).copied().unwrap_or_default(),
        }
    }
}

// Lineage: which live sessions a child's observers and messages answer to.
// Both checks hold the runtimes and then the buses through the handoff, so a
// child's disposal cannot clear its bus and then take a late observer.
impl Sessions {
    /// Observe a live descendant of `parent`, never a persisted parent id or
    /// roster row. Returns the child's bus and the observer's id.
    pub(crate) async fn watch_child(
        &self,
        parent: &str,
        owner: u64,
        child: &str,
        writer: Writer,
    ) -> Result<(Arc<SessionBus>, u64)> {
        let runtimes = self.runtimes.read().await;
        let runtime = runtimes
            .get(child)
            .ok_or_else(|| anyhow!("child is not live"))?;
        if !runtime.ancestor_ids.iter().any(|id| id == parent)
            || runtime
                .ancestor_ids
                .iter()
                .any(|id| !runtimes.contains_key(id))
        {
            anyhow::bail!("not a live descendant of parent");
        }
        let buses = self.buses.read().await;
        let parent_bus = buses
            .get(parent)
            .ok_or_else(|| anyhow!("parent is not live"))?;
        let bus = buses
            .get(child)
            .ok_or_else(|| anyhow!("child is not live"))?
            .clone();
        let mut id = None;
        parent_bus.if_input_owner(owner, || {
            id = Some(bus.observe(writer));
        });
        let id = id.ok_or_else(|| anyhow!("parent input ownership required"))?;
        Ok((bus, id))
    }

    /// Run `deliver` while the lineage from `parent` to `child` is live and
    /// `owner` owns the parent's input. A closed observer channel may drain
    /// events issued before child disposal, but never after the parent or one
    /// of a live child's ancestors is revoked.
    pub(crate) async fn with_child_observation_authority(
        &self,
        parent: &str,
        owner: u64,
        child: &str,
        child_bus: &SessionBus,
        deliver: impl FnOnce(),
    ) -> bool {
        let runtimes = self.runtimes.read().await;
        if !runtimes.contains_key(parent) {
            return false;
        }
        if let Some(runtime) = runtimes.get(child) {
            if !runtime.ancestor_ids.iter().any(|id| id == parent)
                || runtime
                    .ancestor_ids
                    .iter()
                    .any(|id| !runtimes.contains_key(id))
            {
                return false;
            }
        } else if !child_bus.observation_closed() {
            return false;
        }
        let buses = self.buses.read().await;
        let Some(parent_bus) = buses.get(parent) else {
            return false;
        };
        parent_bus.if_input_owner(owner, deliver)
    }
}

#[cfg(test)]
impl Sessions {
    /// Whether a writer would have to wait for the runtimes now.
    pub(crate) fn runtimes_held(&self) -> bool {
        self.runtimes.try_write().is_err()
    }

    /// Hold the buses' write lock until the guard drops.
    pub(crate) async fn hold_buses(
        &self,
    ) -> tokio::sync::RwLockWriteGuard<'_, HashMap<String, Arc<SessionBus>>> {
        self.buses.write().await
    }
}
