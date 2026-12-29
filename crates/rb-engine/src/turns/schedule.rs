//! What starts next in a session, decided in one place.
//!
//! Whatever may let a session start a turn asks for [`Engine::schedule`]: a
//! slot that frees, a message admitted while a swap drains, a note that asks
//! to wake the session, a session that opens. The decision, in order:
//!
//! 1. A closing session, or one with no bus, starts nothing.
//! 2. A child session never starts a lead turn: its run takes its own queue
//!    between turns (`next_child_turn`), and a message to a finished child
//!    runs it again through the spawn path (`submit_to_finished_child`).
//! 3. A held slot starts nothing: the running turn reads the queues at its
//!    next request, and its release schedules again.
//! 4. While a swap drains nothing starts: the session parks once until
//!    admission reopens, then decides again.
//! 5. A waiting message starts a turn. The notes ride it, and it counts as
//!    no wake. While a tool approval waits, only a message that supersedes
//!    it (an interrupt, or one moved to the front) starts.
//! 6. A due loop or a note that asked for a wake starts a wake turn, unless an approval
//!    waits or the session is over its wakes for the hour.
//! 7. An active goal can continue after a normal answer. This is a new
//!    turn of the user's task, independent of the hourly wake allowance.

use super::slot::SlotKind;
use super::{TurnRunner, TurnWork};
use crate::Engine;
use crate::engine_ref::WeakEngine;
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// What a decision started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Started {
    Nothing,
    /// A turn with the next waiting message.
    Input,
    /// A turn for the notes that asked for a wake.
    Wake,
    /// A continuation of a live goal.
    Goal,
}

impl Engine {
    /// Decide soon what starts next in `session_id`, on a task of its own.
    /// One decision waits per session at a time: asking again before it
    /// runs adds nothing.
    pub(crate) fn schedule(self: &Arc<Self>, session_id: &str) {
        self.inbox.adopt(self);
        let Some(runtime) = self.inbox.runtime() else {
            return;
        };
        if !self.turn_slots.mark_scheduled(session_id) {
            return;
        }
        // The task holds no strong handle while it waits for a swap to
        // reopen admission, so an engine its owner dropped (a daemon that
        // handed off) is not kept alive, nor the sessions it holds.
        let engine = WeakEngine::new(self);
        let lifecycle = self.lifecycle.clone();
        let session_id = session_id.to_string();
        runtime.spawn(async move {
            lifecycle.wait_open().await;
            let Some(engine) = engine.upgrade() else {
                return;
            };
            // Unmarked before the decision: what changes from here on asks
            // for one of its own.
            engine.turn_slots.unmark_scheduled(&session_id);
            engine.schedule_now(&session_id).await;
        });
    }

    /// Decide now what starts next in `session_id`, and start it. See the
    /// module's notes for the order.
    pub(crate) async fn schedule_now(self: &Arc<Self>, session_id: &str) -> Started {
        if self.sessions.is_closing(session_id) {
            return Started::Nothing;
        }
        let Some(bus) = self.get_bus(session_id).await else {
            return Started::Nothing;
        };
        if self.spawns.is_child_session(session_id) || self.turn_slots.is_held(session_id) {
            return Started::Nothing;
        }
        let awaiting = self.session_awaiting_approval(session_id).await;
        let input = self.inputs.get(session_id);
        let notes = self.inject_queue(session_id);
        let wants_input = input
            .as_ref()
            .is_some_and(|queue| queue.has_startable(awaiting));
        let loops_due = !awaiting && self.loops.due(session_id) && bus.has_input_owner();
        let wants_wake = !awaiting && (notes.wants_wake() || loops_due);
        let goal = self
            .get_runtime(session_id)
            .await
            .filter(|runtime| !awaiting && runtime.goal_run.pending());
        if !wants_input && !wants_wake && goal.is_none() {
            return Started::Nothing;
        }
        let Ok(operation) = self.admit_start() else {
            // A swap began to drain: park until it reopens.
            self.schedule(session_id);
            return Started::Nothing;
        };
        let per_hour = if wants_wake {
            self.session_inject_config(session_id)
                .await
                .max_wakes_per_hour
        } else {
            0
        };
        let mut slots = self.turn_slots.lock();
        if slots.token(session_id).is_some() {
            return Started::Nothing;
        }
        if let Some(item) = input.as_ref().and_then(|queue| queue.claim_next(awaiting)) {
            let Some(slot) = slots.claim(
                self,
                session_id,
                SlotKind::Turn,
                CancellationToken::new(),
                Some(operation),
            ) else {
                return Started::Nothing;
            };
            drop(slots);
            self.clone().spawn_queued_turn(session_id, bus, slot, item);
            return Started::Input;
        }
        // The claims settle now: a job whose end the model already heard of
        // is no reason for a turn, and uses up no wake. The notes stay in the
        // queue meanwhile, for whoever looks at it.
        notes.settle_claims();
        // Take one prompt only once idle. Other due loops get their own
        // turns so they cannot crowd each other out of the note budget.
        let tick = if loops_due && bus.has_input_owner() {
            self.loops.take(session_id)
        } else {
            None
        };
        let wake = wants_wake
            && (tick.is_some() || notes.has_queued_notes() || notes.has_actionable_message())
            && self
                .injects
                .admit_wake(session_id, per_hour, Instant::now());
        if wants_wake {
            // Spent or over the hour's cap. Notes ride the next request.
            notes.demote_wakes();
        }
        let (work, started) = if wake {
            (TurnWork::Wake(tick.into_iter().collect()), Started::Wake)
        } else if goal
            .as_ref()
            .is_some_and(|runtime| self.take_goal_turn(session_id, runtime, &bus))
        {
            (TurnWork::Goal, Started::Goal)
        } else {
            return Started::Nothing;
        };
        let Some(slot) = slots.claim(
            self,
            session_id,
            SlotKind::Turn,
            CancellationToken::new(),
            Some(operation),
        ) else {
            return Started::Nothing;
        };
        drop(slots);
        let runner = TurnRunner::new(self.clone());
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            runner.run(session_id, bus, slot, work).await;
        });
        started
    }
}

#[cfg(test)]
#[path = "schedule_tests.rs"]
mod tests;
