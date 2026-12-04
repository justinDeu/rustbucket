//! Who runs a turn. The loop in this crate is one answer: a backend that
//! owns its whole loop, such as an external agent program, is another. The
//! engine picks one by the kind of the session's provider entry.
//!
//! Whichever backend runs the turn, the daemon keeps the session, the
//! permission policy and the tools it serves, so tool hooks and approvals
//! behave the same for all of them.
//!
//! A backend runs the turns of a session: a user message, a wake, the
//! continuation of an approval. A child agent's turn always runs
//! [`NativeLoop`], whatever the kind of its provider. `/compact` runs the
//! native summarizer, unless [`BackendCaps::compaction`] says the backend
//! compacts its own context.

use crate::session::{SessionLog, SessionRecord};
use crate::turn::{
    EventSink, RunTurnOptions, TurnInput, TurnOutcome, TurnSetup, run_turn_with_options,
};
use anyhow::Result;
use async_trait::async_trait;

/// What a backend does for the daemon around its turns, so the daemon knows
/// what it must still do itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendCaps {
    /// The daemon compacts the transcript: before a request that would not
    /// fit, and for `/compact`. A backend that owns its context compacts it
    /// itself, and the daemon leaves it alone.
    pub compaction: bool,
}

/// Runs one turn of a session: from the input to the point where the model
/// stops, the user must answer, or the turn is cancelled.
///
/// The backend appends what the turn adds to `session` and saves it through
/// `store`, and sends the turn's events to `events`, in the order they
/// happen. A tool call it runs goes through the tools and the gate in
/// `setup`.
#[async_trait]
pub trait TurnBackend: Send + Sync {
    fn caps(&self) -> BackendCaps;

    async fn run(
        &self,
        setup: &TurnSetup,
        session: &mut SessionRecord,
        store: &dyn SessionLog,
        events: EventSink,
        input: TurnInput,
        options: RunTurnOptions,
    ) -> Result<TurnOutcome>;
}

/// The loop of this crate as a backend: it builds the provider request,
/// streams the answer, runs the tool calls and goes on until the model
/// stops. A kind with no backend of its own runs this.
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeLoop;

#[async_trait]
impl TurnBackend for NativeLoop {
    fn caps(&self) -> BackendCaps {
        BackendCaps { compaction: true }
    }

    async fn run(
        &self,
        setup: &TurnSetup,
        session: &mut SessionRecord,
        store: &dyn SessionLog,
        events: EventSink,
        input: TurnInput,
        options: RunTurnOptions,
    ) -> Result<TurnOutcome> {
        run_turn_with_options(setup, session, store, events, input, options).await
    }
}
