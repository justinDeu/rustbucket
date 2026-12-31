//! Admission fencing, independent of the per-session turn slots.
//!
//! Every callback a VM runs and every turn the host starts is admitted
//! through a [`Lifecycle`]. The host owns the root; each VM's actor holds a
//! child registered into it, so one fence closes them all. A drain never
//! owns a lock while waiting for work. Detached host work inherits its
//! admission so nested persistence can finish after fencing.
//!
//! A swap fences in two steps. [`Lifecycle::begin`] starts the drain:
//! nothing new starts ([`Lifecycle::admit_start`] refuses) while running
//! turns, their scripts and their children go on. Once the host finds
//! nothing left to wait for, [`Lifecycle::close`] closes admission for
//! everything but inherited work, and [`Lifecycle::try_quiesce`] marks the
//! point no operation remains. [`Lifecycle::reopen`] undoes either step.
//! The scripting layer only admits.
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex as StdMutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionError {
    HandoffInProgress,
    NoHandoff,
}
impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::HandoffInProgress => "engine handoff in progress: admission is closed",
            Self::NoHandoff => "no engine handoff is in progress",
        })
    }
}
impl std::error::Error for AdmissionError {}

#[derive(Default)]
struct State {
    /// A swap waits for running work: nothing new starts, and what runs
    /// goes on, its scripts included.
    draining: bool,
    fenced: bool,
    epoch: u64,
    operations: usize,
    children: Vec<Arc<Lifecycle>>,
    actor: Option<rb_lua::actor::ActorHealth>,
    quiesced: bool,
}

#[derive(Default)]
pub struct Lifecycle {
    state: StdMutex<State>,
    changed: tokio::sync::Notify,
    drain_lock: tokio::sync::Mutex<()>,
    /// Set while the daemon shuts down: turns stop at their next safe
    /// boundary, between provider requests.
    pub boundary_stop: Arc<AtomicBool>,
    /// Why the last swap of this daemon did not complete. The host sets it
    /// when a drain fails or a supervisor gives up; parked calls are
    /// answered with it.
    failure: StdMutex<Option<String>>,
}

/// One admission, held through persistence and finish hooks. Dropping a
/// future releases its admission; detached work must take ownership of it.
pub struct Operation(std::sync::Weak<Lifecycle>);

tokio::task_local! {
    static HOST_OPERATION: std::sync::Weak<Lifecycle>;
}

impl Operation {
    /// An operation that admits nothing and holds no drain back: for the
    /// few requests that may run while a handoff is fenced because they
    /// only read state or stop work.
    pub fn unfenced() -> Self {
        Self(std::sync::Weak::new())
    }

    /// Detached completion work inherits admission, even after fencing starts.
    pub fn child(&self) -> Self {
        if let Some(lifecycle) = self.0.upgrade() {
            let mut state = lifecycle.state.lock().unwrap_or_else(|e| e.into_inner());
            state.operations += 1;
        }
        Self(self.0.clone())
    }

    pub async fn run<T>(self, work: impl std::future::Future<Output = T>) -> T {
        let lifecycle = self.0.clone();
        HOST_OPERATION
            .scope(lifecycle, async move {
                let _operation = self;
                work.await
            })
            .await
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        let Some(lifecycle) = self.0.upgrade() else {
            return;
        };
        let mut state = lifecycle.state.lock().unwrap_or_else(|e| e.into_inner());
        state.operations -= 1;
        lifecycle.changed.notify_waiters();
    }
}
impl Lifecycle {
    pub fn failure(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.failure.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn watch_actor(&self, health: rb_lua::actor::ActorHealth) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).actor = Some(health);
    }

    pub fn has_stuck_actor(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.actor.as_ref().is_some_and(|actor| actor.is_stuck())
            || state.children.iter().any(|child| child.has_stuck_actor())
    }

    pub fn register(&self, child: &Arc<Lifecycle>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        child.fence(state.fenced, state.epoch);
        if !state.children.iter().any(|gate| Arc::ptr_eq(gate, child)) {
            state.children.push(child.clone());
        }
    }

    fn fence(&self, fenced: bool, epoch: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.fenced = fenced;
        state.epoch = epoch;
        for child in state.children.iter() {
            child.fence(fenced, epoch);
        }
        self.changed.notify_waiters();
    }

    /// Wait until every child has no admitted operation left in `epoch`.
    pub async fn quiet_children(&self, epoch: u64) -> Result<(), AdmissionError> {
        let children: Vec<_> = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .children
            .clone();
        for child in children {
            child.quiet(epoch).await?;
        }
        Ok(())
    }

    pub fn admit(self: &Arc<Self>) -> Result<Operation, AdmissionError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let inherited = HOST_OPERATION
            .try_with(|parent| parent.ptr_eq(&Arc::downgrade(self)))
            .unwrap_or(false);
        if state.fenced && !inherited {
            return Err(AdmissionError::HandoffInProgress);
        }
        state.operations += 1;
        Ok(Operation(Arc::downgrade(self)))
    }

    /// [`Lifecycle::admit`] for work that starts something new: a turn, a
    /// command, a client's change to a session. Refused from the moment a
    /// swap begins to drain, while [`Lifecycle::admit`] still admits the
    /// work the drain waits for.
    pub fn admit_start(self: &Arc<Self>) -> Result<Operation, AdmissionError> {
        if self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .draining
        {
            return Err(AdmissionError::HandoffInProgress);
        }
        self.admit()
    }

    /// Whether a swap drains or is past its drain: nothing new starts.
    pub fn is_draining(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.draining || state.fenced
    }

    /// Whether admission is closed: the drain finished waiting and the
    /// swap is past it.
    pub fn is_fenced(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).fenced
    }

    /// Wake a long wait tool as soon as the daemon starts draining.
    pub async fn wait_draining(&self) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_draining() {
                return;
            }
            notified.await;
        }
    }

    /// Wait until new work may start again: no drain runs and admission
    /// is open.
    pub async fn wait_open(&self) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !state.fenced && !state.draining {
                    return;
                }
            }
            notified.await;
        }
    }

    /// Wait until no admitted operation of `epoch` remains. `NoHandoff` when
    /// the fence opened or moved on meanwhile.
    pub async fn quiet(&self, epoch: u64) -> Result<(), AdmissionError> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !state.fenced || state.epoch != epoch {
                    return Err(AdmissionError::NoHandoff);
                }
                if state.operations == 0 {
                    return Ok(());
                }
            }
            notified.await;
        }
    }

    /// Resolves at the next change of admitted work: an operation ended or
    /// began, or the fence moved. A drain re-reads what it waits for then.
    pub async fn changed(&self) {
        self.changed.notified().await;
    }

    /// The admitted operations, children included.
    pub fn operations(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.operations
            + state
                .children
                .iter()
                .map(|child| child.operations())
                .sum::<usize>()
    }

    // The host's fence control. These are for the engine that owns the root
    // lifecycle; scripts and clients never call them, so they are hidden from
    // the documented surface.

    /// Begin a drain for a new generation and return it: nothing new
    /// starts ([`Lifecycle::admit_start`]), and what runs goes on.
    #[doc(hidden)]
    pub fn begin(&self) -> Result<u64, AdmissionError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.fenced || state.draining {
            return Err(AdmissionError::HandoffInProgress);
        }
        state.epoch = state.epoch.wrapping_add(1);
        state.draining = true;
        state.quiesced = false;
        self.changed.notify_waiters();
        Ok(state.epoch)
    }

    /// Close admission for `epoch`, whose drain found nothing left to wait
    /// for: from now on only inherited work is admitted, in this lifecycle
    /// and in every child.
    #[doc(hidden)]
    pub fn close(&self, epoch: u64) -> Result<(), AdmissionError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !(state.draining || state.fenced) || state.epoch != epoch {
            return Err(AdmissionError::NoHandoff);
        }
        state.fenced = true;
        for child in state.children.iter() {
            child.fence(true, epoch);
        }
        self.changed.notify_waiters();
        Ok(())
    }

    /// The current generation.
    pub fn epoch(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).epoch
    }

    /// `Ok` while `generation` is the one that drains or is fenced.
    pub fn check(&self, generation: u64) -> Result<(), AdmissionError> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !(state.draining || state.fenced) || state.epoch != generation {
            return Err(AdmissionError::NoHandoff);
        }
        Ok(())
    }

    /// Reopen admission after `generation` drained or fenced it, moving to
    /// a new generation. `NoHandoff` when it is not that generation.
    #[doc(hidden)]
    pub fn reopen(&self, generation: u64) -> Result<(), AdmissionError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !(state.draining || state.fenced) || state.epoch != generation {
            return Err(AdmissionError::NoHandoff);
        }
        state.draining = false;
        state.fenced = false;
        state.quiesced = false;
        self.reopen_locked(&mut state);
        Ok(())
    }

    /// Reopen admission when the generation is still `epoch`, whether or not
    /// it is fenced: a drain that failed rolls back with this. True when it
    /// reopened.
    #[doc(hidden)]
    pub fn reopen_if_epoch(&self, epoch: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.epoch != epoch {
            return false;
        }
        state.draining = false;
        state.fenced = false;
        state.quiesced = false;
        self.reopen_locked(&mut state);
        true
    }

    /// The reopen itself, with `state` held: a new generation and the
    /// children unfenced.
    fn reopen_locked(&self, state: &mut State) {
        state.epoch = state.epoch.wrapping_add(1);
        for child in state.children.iter() {
            child.fence(false, state.epoch);
        }
        self.changed.notify_waiters();
    }

    /// The drain lock, or `HandoffInProgress` when another drain holds it.
    pub fn try_drain(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, AdmissionError> {
        self.drain_lock
            .try_lock()
            .map_err(|_| AdmissionError::HandoffInProgress)
    }

    /// Whether the drain of the fenced generation reached quiescence.
    pub fn is_quiesced(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quiesced
    }

    /// Record that `epoch` drained to quiescence, when no operation is
    /// admitted: from then on [`Lifecycle::admit_draining`] refuses too.
    /// False while work remains. `NoHandoff` when `epoch` is not the fenced
    /// generation.
    #[doc(hidden)]
    pub fn try_quiesce(&self, epoch: u64) -> Result<bool, AdmissionError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.fenced || state.epoch != epoch {
            return Err(AdmissionError::NoHandoff);
        }
        let busy =
            state.operations > 0 || state.children.iter().any(|child| child.operations() > 0);
        if busy {
            return Ok(false);
        }
        state.quiesced = true;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stale generation's reopen or rollback touches nothing.
    #[test]
    fn a_stale_reopen_takes_nothing() {
        let lifecycle = Lifecycle::default();
        let first = lifecycle.begin().unwrap();
        assert_eq!(lifecycle.reopen(first), Ok(()));
        let second = lifecycle.begin().unwrap();
        assert_eq!(lifecycle.reopen(first), Err(AdmissionError::NoHandoff));
        assert!(!lifecycle.reopen_if_epoch(first));
        assert_eq!(lifecycle.check(second), Ok(()));
        assert!(lifecycle.reopen_if_epoch(second));
    }

    /// While a drain waits nothing new starts and running work goes on;
    /// once closed, nothing is admitted, and quiescence waits for the rest.
    #[test]
    fn a_drain_stops_starts_then_closes_admission() {
        let lifecycle = Arc::new(Lifecycle::default());
        let epoch = lifecycle.begin().unwrap();
        assert!(lifecycle.admit_start().is_err());
        let held = lifecycle.admit().unwrap();
        lifecycle.close(epoch).unwrap();
        assert!(lifecycle.admit().is_err());
        assert_eq!(lifecycle.try_quiesce(epoch), Ok(false));
        drop(held);
        assert_eq!(lifecycle.try_quiesce(epoch), Ok(true));
        lifecycle.reopen(epoch).unwrap();
        assert!(lifecycle.admit_start().is_ok());
    }
}
