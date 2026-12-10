//! What a session's `wait` tool blocks on: the per-session attention, one
//! queue of the events a running wait can be told of and one `Notify` that
//! ends it.
//!
//! A producer fires an event the moment the thing happens — a watched child
//! ends (`SpawnService::finish`), a delegation message reaches the session
//! (`send_message`, never a passive one), the user steers the running turn
//! (`submit_input`), a note that asked to wake the session is queued (a job
//! or a monitor ended, an `Inject`: `queue_core_note`, `inject`). A wait drains the queue each time it wakes, so an event
//! that fired before it started is still in the queue at its entry: the race
//! between the event and the listen cannot lose one. The events are only
//! signals; the truth they point at lives where it always did (the run
//! table, the delegation receipts, the input queue), and the wait reads that
//! state again before it answers, so an event a wait did not act on costs
//! nothing and lies about nothing.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex;

/// One thing a session's `wait` can be told of. It names the thing and never
/// carries its text: a message and a steer arrive with the next request
/// through the inject path, once, from their real source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WaitEvent {
    /// The run `spawn_id` ended. The alias and the status are what the run
    /// table recorded, so a run that has left the table (a foreground one)
    /// can still be named.
    ChildFinished {
        spawn_id: String,
        alias: String,
        status: String,
    },
    /// The sender (a run's alias, else its session id) queued an actionable
    /// delegation message.
    Message { from: String, action_id: String },
    /// The user steered the running turn.
    Steer,
    /// A note that asked to wake the session reached its queue: a job or a
    /// monitor ended, or a client or script injected one. The wait reads the
    /// queue for the truth. The note itself rides the next request.
    Notice,
}

/// The events one session waits on.
pub(crate) struct Attention {
    notify: tokio::sync::Notify,
    events: Mutex<VecDeque<WaitEvent>>,
}

impl Attention {
    /// Fire `event` and wake every wait of the session.
    pub(crate) fn fire(&self, event: WaitEvent) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(event);
        self.notify.notify_waiters();
    }

    /// Take every event that fired and has not been taken. A wait drains the
    /// queue each time it wakes; what it does not act on is recovered from
    /// the state the event pointed at, so dropping it loses nothing.
    pub(crate) fn take(&self) -> Vec<WaitEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    /// The future that ends at the next [`Attention::fire`]. Create and
    /// enable it before reading the state it guards, as the wait tool does.
    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }
}

/// Every session's attention. A map made on first use, like the inject
/// queues; a session's entry goes when it closes. The spawn service holds a
/// clone so a child's end reaches the same queue the parent's `wait` drains.
#[derive(Clone, Default)]
pub(crate) struct Attentions {
    of: Arc<Mutex<HashMap<String, Arc<Attention>>>>,
}

impl Attentions {
    /// The attention of `session_id`.
    pub(crate) fn of(&self, session_id: &str) -> Arc<Attention> {
        self.of
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_string())
            .or_insert_with(|| {
                Arc::new(Attention {
                    notify: tokio::sync::Notify::new(),
                    events: Mutex::new(VecDeque::new()),
                })
            })
            .clone()
    }

    /// Fire `event` at `session_id`.
    pub(crate) fn fire(&self, session_id: &str, event: WaitEvent) {
        self.of(session_id).fire(event);
    }

    /// Drop the attention of a session that closed.
    pub(crate) fn forget(&self, session_id: &str) {
        self.of
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn events_survive_until_a_wait_takes_them() {
        let attentions = Attentions::default();
        let attention = attentions.of("s");
        // The event fires before anyone listens: the entry race a wait closes
        // at its door.
        attention.fire(WaitEvent::Steer);
        assert_eq!(attention.take(), vec![WaitEvent::Steer]);
        assert!(attention.take().is_empty());
        // A wait enabled before the fire is woken by it.
        let notified = attention.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        attention.fire(WaitEvent::Message {
            from: "review-1".into(),
            action_id: "found-race".into(),
        });
        notified.await;
        assert_eq!(
            attention.take(),
            vec![WaitEvent::Message {
                from: "review-1".into(),
                action_id: "found-race".into(),
            }]
        );
    }

    #[test]
    fn a_session_entry_goes_when_it_closes() {
        let attentions = Attentions::default();
        attentions.fire("s", WaitEvent::Steer);
        let before = attentions.of("s");
        attentions.forget("s");
        let after = attentions.of("s");
        assert!(
            !Arc::ptr_eq(&before, &after),
            "a closed session's attention is not the next one of the same name"
        );
    }
}
