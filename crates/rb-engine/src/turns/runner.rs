//! The one lifecycle of a turn, whoever starts it: claim the session's turn
//! slot, drain the turn's events to the session bus, run it, report its
//! error, end it with its result, free the slot, drain the wakes that queued
//! meanwhile, announce the approval it paused on, and send `TurnReady`.

use super::QueueItem;
use crate::*;
use rb_ipc::stream::{Event, FailureKind};
use tokio::sync::{mpsc, oneshot};

/// What a turn does once it holds the session's slot.
pub enum TurnWork {
    /// A user message (typed text or a skill invocation) and the model's
    /// reply to it.
    Message(Vec<ContentBlock>),
    /// Owner-admitted text, before mention expansion or hooks.
    OwnerMessage {
        blocks: Vec<ContentBlock>,
        text: String,
    },
    /// `/compact`: summarize the older part of the conversation.
    Compact { instructions: Option<String> },
    /// The answer to the approval batch the session paused on, with the
    /// calls held with it.
    Approval {
        decisions: HashMap<String, ApprovalDecision>,
        held: Vec<HeldCall>,
    },
    /// Notes queued with a wake: a monitor fired, a background job ended, a
    /// client sent `Inject`. They open the turn. Nobody asked for it, so its
    /// failure is not reported to the session's clients.
    Wake,
    /// A message from the session's input queue and the reply to it.
    Queued(QueueItem),
    /// The turn that parked on a call across a daemon swap goes on: the
    /// call has its result now, and the model reads it in an ordinary next
    /// request.
    Resume,
}

/// Runs turns for the engine's sessions. Cheap to make: it holds the app.
pub struct TurnRunner {
    app: SharedApp,
}

impl TurnRunner {
    pub fn new(app: SharedApp) -> Self {
        Self { app }
    }

    /// Atomically claim `session_id`'s turn slot, returning the new turn's
    /// cancel token, or `None` if a turn is already in flight. Merging the
    /// "already in progress" check with the insert closes the window in which
    /// a monitor wake could claim the slot between a client turn's check and
    /// its insert.
    pub async fn claim(&self, session_id: &str) -> Option<CancellationToken> {
        self.claim_checked(session_id).await.ok().flatten()
    }

    /// Unlike the compatibility `claim`, distinguishes a handoff fence from
    /// an occupied session slot.
    pub async fn claim_checked(
        &self,
        session_id: &str,
    ) -> Result<Option<CancellationToken>, crate::AdmissionError> {
        let operation = self.app.admit_start()?;
        self.claim_with(session_id, operation).await
    }

    /// Claim the slot for the continuation of a turn that paused for an
    /// approval. Unlike a new turn it may start while a swap's drain waits:
    /// it finishes work the drain waits for.
    pub async fn claim_continuation(&self, session_id: &str) -> Option<CancellationToken> {
        let operation = self.app.admit_operation().ok()?;
        self.claim_with(session_id, operation).await.ok().flatten()
    }

    async fn claim_with(
        &self,
        session_id: &str,
        operation: crate::Operation,
    ) -> Result<Option<CancellationToken>, crate::AdmissionError> {
        self.app.note_activity();
        let mut turns = self.app.active_turns.lock().await;
        if turns.contains_key(session_id) {
            return Ok(None);
        }
        let token = CancellationToken::new();
        turns.insert(session_id.to_string(), token.clone());
        self.app
            .lifecycle
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), operation);
        Ok(Some(token))
    }

    /// Free a slot that was claimed and ended with no turn, a command that
    /// asked for none. What queued meanwhile goes on: the wakes, and the
    /// next message of the input queue.
    pub async fn release(&self, session_id: &str) {
        self.free(session_id).await;
        // What a non-turn claim left marked reloads, if nothing claims the
        // slot first. In a task: the command's reply does not wait for it.
        self.app.spawn_apply_pending(session_id.to_string());
    }

    /// [`TurnRunner::release`] without the look at the reload mark.
    pub(crate) async fn free(&self, session_id: &str) {
        self.app.active_turns.lock().await.remove(session_id);
        self.app
            .lifecycle
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        self.app.clone().spawn_wake_drain(session_id.to_string());
        self.app.clone().spawn_input_drain(session_id.to_string());
    }

    /// Run `work` for `session_id` in the slot claimed with `cancel`, with its
    /// events going to `bus`, and free the slot when it ends.
    pub async fn run(
        &self,
        session_id: String,
        bus: Arc<bus::SessionBus>,
        cancel: CancellationToken,
        work: TurnWork,
    ) {
        let app = &self.app;
        let _operation = app
            .lifecycle
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session_id);
        // Every event of the turn, its own and the ones announced for it
        // below, carries this id in the session's stream.
        let turn_id = uuid::Uuid::new_v4().to_string();
        let (turn_tx, drain) = spawn_turn_drain(bus.clone(), turn_id.clone());
        let labels = Labels::of(&work);
        // The slot is held and nothing has run: the turn boundary at which a
        // session another session's `/reload` left stale catches up. The
        // continuation of an approval keeps the runtime it paused on.
        if !matches!(work, TurnWork::Approval { .. }) {
            app.reload_held(&session_id).await;
        }
        // What started the turn, for `turn.finished`.
        let origin = match &work {
            TurnWork::Message(blocks) | TurnWork::OwnerMessage { blocks, .. } => {
                crate::hooks::origin_of(blocks)
            }
            TurnWork::Wake | TurnWork::Resume => TurnOrigin::Wake,
            TurnWork::Compact { .. } | TurnWork::Approval { .. } | TurnWork::Queued(_) => {
                TurnOrigin::Client
            }
        };
        // A compaction has no request to carry what the user types meanwhile.
        let compacting = matches!(work, TurnWork::Compact { .. });
        app.inputs.set_compacting(&session_id, compacting);

        let wake_attempt = matches!(&work, TurnWork::Wake)
            .then(|| app.inject_queue(&session_id).begin_attempted_wake());
        let task = {
            let app = app.clone();
            let session_id = session_id.clone();
            let turn_id = turn_id.clone();
            tokio::spawn(async move {
                match work {
                    TurnWork::Message(blocks) => {
                        let turn = TurnMeta {
                            turn_id,
                            origin: crate::hooks::origin_of(&blocks),
                            ..TurnMeta::default()
                        };
                        app.send_message_in(&session_id, blocks, turn_tx, cancel, turn)
                            .await
                    }
                    TurnWork::OwnerMessage { blocks, text } => {
                        let turn = TurnMeta {
                            turn_id,
                            origin: crate::hooks::origin_of(&blocks),
                            ..TurnMeta::default()
                        };
                        app.send_owner_message_in(&session_id, blocks, text, turn_tx, cancel, turn)
                            .await
                    }
                    TurnWork::Queued(item) => {
                        let turn = TurnMeta {
                            turn_id,
                            ..TurnMeta::default()
                        };
                        app.run_queued_turn(&session_id, item, turn_tx, cancel, turn)
                            .await
                    }
                    TurnWork::Wake => {
                        let turn = TurnMeta {
                            turn_id,
                            origin: TurnOrigin::Wake,
                            ..TurnMeta::default()
                        };
                        app.run_turn_in(&session_id, turn_tx, cancel, turn, TurnInput::Wake)
                            .await
                    }
                    TurnWork::Resume => {
                        let turn = TurnMeta {
                            turn_id,
                            origin: TurnOrigin::Wake,
                            ..TurnMeta::default()
                        };
                        app.run_turn_in(&session_id, turn_tx, cancel, turn, TurnInput::Continue)
                            .await
                    }
                    TurnWork::Compact { instructions } => app
                        .compact_session(&session_id, instructions, turn_tx, cancel)
                        .await
                        .map(|()| None),
                    TurnWork::Approval { decisions, held } => {
                        let turn = TurnMeta {
                            turn_id,
                            ..TurnMeta::default()
                        };
                        app.handle_batch_approval_in(
                            &session_id,
                            decisions,
                            held,
                            turn_tx,
                            cancel,
                            turn,
                        )
                        .await
                    }
                }
            })
        };

        let outcome = task.await;
        drain.settle().await;
        if let Some(attempt) = wake_attempt {
            app.inject_queue(&session_id).finish_attempted_wake(attempt);
        }
        // What the turn took from the input queue and did not store waits for
        // the next turn.
        if let Some(queue) = app.inputs.get(&session_id) {
            queue.release_claims();
        }
        app.inputs.set_compacting(&session_id, false);

        // The turn ends in the order its stream tells it: the error, the
        // result, and, once the slot is free, the approval it paused on and
        // `TurnReady`. The result goes out while the turn still holds the
        // slot. A wake that claimed the slot first would send its first
        // events into this turn's summary, and the stream would show them
        // before this turn's result.
        let mut approval = None;
        match outcome {
            Ok(Ok(event)) => approval = event,
            Ok(Err(e)) => {
                tracing::error!(error = %e, "{}", labels.failed);
                // Tagged, so a client can tell an expired key from a
                // flaky network without reading the message.
                labels.report(
                    &bus,
                    &turn_id,
                    Event::Error {
                        code: rb_agent::turn::failure_kind(&e).as_str().to_string(),
                        message: format!("{e:#}"),
                        retryable: rb_agent::turn::is_retryable(&e),
                    },
                );
            }
            Err(join_err) if join_err.is_cancelled() => {
                // With cooperative cancel this branch is unexpected —
                // the task isn't aborted from the outside any more.
                // Keep it as a safety net so a panic-from-cancel
                // anywhere upstream still produces a clean log.
                labels.log_cancelled(&session_id);
            }
            Err(join_err) => {
                tracing::error!(error = %join_err, "{}", labels.panicked);
                labels.report(
                    &bus,
                    &turn_id,
                    Event::Error {
                        code: FailureKind::Internal.as_str().to_string(),
                        message: format!("{}: {join_err}", labels.panic_message),
                        retryable: false,
                    },
                );
            }
        }
        // A turn that only paused for an approval is not over: its result
        // comes when the continuation ends.
        let over = !app.session_awaiting_approval(&session_id).await;
        let finished = if over {
            Some(app.finish_turn_in(&bus, &session_id, Some(&turn_id)).await)
        } else {
            None
        };
        if over {
            // The end-of-turn file snapshot, before the slot frees: the next
            // turn's pre-turn snapshot lands in the chain after it.
            app.snapshot_turn_end(&session_id).await;
        }
        app.active_turns.lock().await.remove(&session_id);
        // A turn that stopped on a park no swap will answer goes on.
        app.spawn_settle_stale_park(session_id.clone());
        if let Some(result) = &finished {
            app.announce_turn_finished(&session_id, &turn_id, result, origin)
                .await;
        }
        // The slot is free again — run any wake that queued while this turn
        // was in flight (issue #94).
        app.clone().spawn_wake_drain(session_id.clone());
        // Announced only now: a fast client answers at once, and the
        // single-turn guard refuses an answer while the slot is held.
        if let Some(event) = approval {
            bus.send_in_turn(event, &turn_id);
        }
        // Broadcast TurnReady *after* the slot is freed so a client knows it
        // can safely submit a queued message without hitting the "a turn is
        // already in progress" guard, and after the turn's error and result,
        // so a client that treats TurnReady as the end of the turn has seen
        // every event the turn produced. Held back while the turn is only
        // paused for an approval, which a client submitting a message would
        // void.
        if over {
            app.send_turn_ready(&bus, &session_id, Some(&turn_id));
            // After `TurnReady`, in a task: the reload delays nothing.
            app.spawn_apply_pending(session_id.clone());
        }
        // The next waiting message starts its turn only now, so a client sees
        // this turn end before the next one begins.
        app.clone().spawn_input_drain(session_id);
    }
}

/// How a turn of each kind reports in the log and to the session's clients.
struct Labels {
    /// Logged when the turn returns an error.
    failed: &'static str,
    /// Logged when the turn's task panicked.
    panicked: &'static str,
    /// Opens the error of a panicked task.
    panic_message: &'static str,
    /// The turn's failure goes to the session's clients as an `error` event.
    /// A turn nobody asked for fails quietly: the failure is only noted for
    /// the turn's result, which says it.
    reported: bool,
    cancelled: Cancelled,
}

enum Cancelled {
    Warn(&'static str),
    Info(&'static str),
    Silent,
}

impl Labels {
    fn of(work: &TurnWork) -> Self {
        match work {
            TurnWork::Message(_)
            | TurnWork::OwnerMessage { .. }
            | TurnWork::Queued(_)
            | TurnWork::Compact { .. } => Self {
                failed: "send_message failed",
                panicked: "send_message task panicked",
                panic_message: "turn task panicked",
                reported: true,
                cancelled: Cancelled::Warn("send_message task was hard-cancelled"),
            },
            TurnWork::Resume => Self {
                failed: "the continuation of a parked turn failed",
                panicked: "parked turn continuation panicked",
                panic_message: "parked turn continuation panicked",
                reported: true,
                cancelled: Cancelled::Info("the continuation of a parked turn was cancelled"),
            },
            TurnWork::Approval { .. } => Self {
                failed: "handle_batch_approval failed",
                panicked: "batch approval task panicked",
                panic_message: "batch approval task panicked",
                reported: true,
                cancelled: Cancelled::Info("batch approval continuation was cancelled"),
            },
            TurnWork::Wake => Self {
                failed: "wake turn failed",
                panicked: "wake turn task panicked",
                panic_message: "wake turn task panicked",
                reported: false,
                cancelled: Cancelled::Silent,
            },
        }
    }

    /// Say that the turn failed: to the clients, or, for a turn nobody asked
    /// for, only to the turn's summary, so its result is not a success.
    fn report(&self, bus: &bus::SessionBus, turn_id: &str, error: Event) {
        if self.reported {
            bus.send_event(error, Some(turn_id));
        } else {
            bus.observe_event(&error);
        }
    }

    fn log_cancelled(&self, session_id: &str) {
        match self.cancelled {
            Cancelled::Warn(message) => tracing::warn!(session_id, "{message}"),
            Cancelled::Info(message) => tracing::info!(session_id, "{message}"),
            Cancelled::Silent => {}
        }
    }
}

/// Forwards a running turn's events to the session bus.
struct TurnDrain {
    settle: oneshot::Sender<oneshot::Sender<()>>,
}

impl TurnDrain {
    /// Call once the turn's own task has returned. Waits until every event the
    /// turn sent has reached the bus.
    ///
    /// It does not wait for the turn's sender to close. A task the turn
    /// detached, such as the subscription-usage fetch, holds a clone and can
    /// outlive the turn by minutes. The drain forwards what such a task sends
    /// later straight to the bus.
    async fn settle(self) {
        let (reply, done) = oneshot::channel();
        if self.settle.send(reply).is_err() {
            return;
        }
        let _ = done.await;
    }
}

/// Start forwarding a turn's events to `bus`. Returns the sender the turn
/// writes to and the handle to settle it with.
fn spawn_turn_drain(
    bus: Arc<bus::SessionBus>,
    turn_id: String,
) -> (mpsc::UnboundedSender<ServerEvent>, TurnDrain) {
    let (turn_tx, mut turn_rx) = mpsc::unbounded_channel::<ServerEvent>();
    let (settle_tx, mut settle_rx) = oneshot::channel::<oneshot::Sender<()>>();
    tokio::spawn(async move {
        let reply = loop {
            tokio::select! {
                // Queued events first, so none the turn sent is left behind
                // when the settle request is answered.
                biased;
                event = turn_rx.recv() => match event {
                    Some(event) => bus.send_in_turn(event, &turn_id),
                    None => break None,
                },
                reply = &mut settle_rx => {
                    // The turn returned before settle was called, so all it
                    // sent is queued. `try_recv` takes it without yielding.
                    while let Ok(event) = turn_rx.try_recv() {
                        bus.send_in_turn(event, &turn_id);
                    }
                    break Some(reply);
                }
            }
        };
        // Every sender dropped before the settle request came: wait for it.
        let reply = match reply {
            Some(reply) => reply,
            None => settle_rx.await,
        };
        if let Ok(reply) = reply {
            let _ = reply.send(());
        }
        // What a task the turn detached sends later belongs to no turn.
        while let Some(event) = turn_rx.recv().await {
            bus.send(event);
        }
    });
    (turn_tx, TurnDrain { settle: settle_tx })
}
