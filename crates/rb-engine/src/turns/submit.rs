//! Giving a session input from the user while it works: `SubmitInput`, the
//! queue's own requests, and the turns the queue starts.
//!
//! A message is admitted once (by `client_msg_id`), stored in the session's
//! queue and then follows its `Delivery`:
//!
//! - an idle session starts a turn with it, whatever the delivery;
//! - `Steer` joins the running turn at its next provider request. The turn
//!   takes the message through [`SteerView`] and the daemon never reorders a
//!   steer behind the turn's own tool results;
//! - `Queue` starts a turn when the running one ends. One message starts
//!   each turn, in admission order;
//! - `Interrupt` cancels the running turn, which leaves every tool call
//!   answered, and starts the next one with the message.
//!
//! A steer that arrives when its turn cannot take it (the turn compacts, or
//! ends before another request) stays in the queue and starts a turn of its
//! own, as a queued message does.

use super::queue::{Admitted, Edited, QueueItem, Removed, SessionQueue, publish};
use super::slot::{SlotKind, TurnSlot};
use crate::*;
use rb_ipc::{Admission, Delivery, ImageInput, MentionPayload};
use rb_schema::transcript::assemble_user_blocks;

/// The longest `client_msg_id` the daemon takes.
const MAX_CLIENT_MSG_ID: usize = 128;

/// What a client sent with `SubmitInput`.
#[derive(Clone, Debug)]
pub struct Submission {
    pub content: String,
    pub mentions: Vec<MentionPayload>,
    pub images: Vec<ImageInput>,
    pub delivery: Delivery,
    /// Empty: the daemon makes one up.
    pub client_msg_id: String,
}

/// Why the daemon says a steer waits for the turn to end.
const COMPACTING_NOTE: &str = "the turn is compacting: the message goes out when it ends";

/// Why the daemon says a message waits while the daemon is being replaced.
pub const SWAP_NOTE: &str = "queued until the daemon update finishes";

impl Engine {
    /// The queue of `session_id`. A session opened through `open_session`
    /// has its own, loaded from its directory. One that was not (a test
    /// record) gets an empty queue kept in its directory.
    pub(crate) async fn session_queue(&self, session_id: &str) -> Arc<SessionQueue> {
        if let Some(queue) = self.inputs.get(session_id) {
            return queue;
        }
        let path = self.store.queue_path(session_id);
        self.inputs
            .get_or_insert_with(session_id, || SessionQueue::new(Some(path)))
    }

    /// Load the queue a session left on disk, for a session that was just
    /// opened. A live session keeps the queue it has: a reopen on a live bus
    /// must not forget a message the daemon holds.
    pub(crate) fn load_queue(&self, session: &SessionRecord, live: bool) {
        if live && self.inputs.get(&session.id).is_some() {
            return;
        }
        let stored: std::collections::HashSet<&str> =
            session.messages.iter().map(|m| m.id.as_str()).collect();
        let queue = SessionQueue::load(self.store.queue_path(&session.id), &stored);
        self.inputs.set(&session.id, queue);
    }

    /// Admit a message a client sent. See the module's notes for what each
    /// delivery does. Returns `InputAdmitted`. `from` is the name the
    /// client gave in `Hello`.
    pub async fn submit_input(
        self: &Arc<Self>,
        session_id: &str,
        from: &str,
        submission: Submission,
    ) -> Result<ServerEvent> {
        let mut operation = Some(self.admit_operation()?);
        self.note_activity();
        // A child agent that finished takes a message as any idle session
        // does: it runs again with it, under its parent's authority.
        if self.get_session(session_id).await.is_none() {
            return self
                .clone()
                .submit_to_finished_child(session_id, submission)
                .await;
        }
        // A child's turns are its run's: the run takes what waits in the
        // child's queue when a turn ends, and no turn of the plain kind ever
        // starts for a child.
        let child = self.spawns.is_child_session(session_id);
        let Submission {
            content,
            mentions,
            images,
            delivery,
            client_msg_id,
        } = submission;
        let client_msg_id = if client_msg_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else if client_msg_id.len() > MAX_CLIENT_MSG_ID
            || client_msg_id.chars().any(char::is_control)
        {
            return Err(anyhow!(
                "client_msg_id is at most {MAX_CLIENT_MSG_ID} characters and has no control characters"
            ));
        } else {
            client_msg_id
        };
        let queue = self.session_queue(session_id).await;
        let admitted = |seq, delivery, outcome, note| ServerEvent::InputAdmitted {
            session_id: session_id.to_string(),
            client_msg_id: client_msg_id.clone(),
            seq,
            delivery,
            outcome,
            note,
        };

        let bus = self
            .get_bus(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let awaiting = self.session_awaiting_approval(session_id).await;
        let uncertain = |message| ServerEvent::InputAdmissionUncertain {
            session_id: session_id.to_string(),
            client_msg_id: client_msg_id.clone(),
            message,
        };
        let retried = match queue.retry(&client_msg_id)? {
            Some(Admitted::Repeat { seq }) => {
                return Ok(admitted(seq, delivery, Admission::Duplicate, None));
            }
            Some(Admitted::Uncertain { message }) => return Ok(uncertain(message)),
            Some(Admitted::Fresh(item)) => Some(item),
            None => None,
        };
        let owner_text = content.clone();
        let blocks = if let Some(item) = &retried {
            item.content.clone()
        } else {
            if content.trim().is_empty() {
                return Err(anyhow!("the message is empty"));
            }
            let blocks = self
                .user_blocks(session_id, content, mentions, images)
                .await?;
            self.screen_prompt(session_id, &blocks).await?;
            blocks
        };

        let delivery = retried.as_ref().map_or(delivery, |item| item.delivery);
        let compacting = self.inputs.is_compacting(session_id);
        // While a swap drains, input waits in the queue: a busy daemon would
        // otherwise never drain. The daemon after the swap starts it.
        let draining = self.lifecycle.is_draining();
        let (delivery, note) = if draining {
            (Delivery::Queue, Some(SWAP_NOTE.to_string()))
        } else if compacting && delivery == Delivery::Steer {
            (Delivery::Queue, Some(COMPACTING_NOTE.to_string()))
        } else {
            (delivery, None)
        };

        // Stored, and synced, before the turn lock, so its fsyncs do not run
        // under it. The message is held until the lock is ours.
        let item = match if let Some(item) = retried {
            Admitted::Fresh(item)
        } else {
            queue
                .admit_held(
                    client_msg_id.as_str(),
                    delivery,
                    blocks,
                    from.to_string(),
                    Some(owner_text),
                )
                .map_err(|e| anyhow!("could not admit the message: {e}"))?
        } {
            Admitted::Fresh(item) => item,
            Admitted::Uncertain { message } => return Ok(uncertain(message)),
            // The same id was admitted while the message was built.
            Admitted::Repeat { seq } => {
                return Ok(admitted(seq, delivery, Admission::Duplicate, None));
            }
        };
        let held = Held {
            engine: self,
            session_id,
            queue: &queue,
            message_id: Some(item.message_id.clone()),
        };

        // The turn slot and what a turn can take change together: a turn
        // that ends in between would free the slot, look at the queue and
        // find nothing, and leave the message with nobody to start it.
        let mut started = None;
        let mut after_drain = false;
        let mut run_ended = false;
        let (outcome, seq) = {
            let mut slots = self.turn_slots.lock();
            held.release();
            let seq = item.seq;
            let outcome = match slots.token(session_id) {
                Some(token) => {
                    if delivery == Delivery::Interrupt {
                        // Announced before the signal: a turn that winds down
                        // at once sends `TurnReady`, and the cancel must not
                        // follow the end of the turn it ended.
                        bus.send(ServerEvent::TurnCancelled {
                            session_id: session_id.to_string(),
                        });
                        token.cancel();
                    } else if delivery == Delivery::Steer {
                        // The running turn takes the message at its next
                        // request. A `wait` of the turn's ends now instead of
                        // sitting on the steer until its timeout; the message
                        // itself still travels the one delivery path.
                        self.attention
                            .fire(session_id, crate::attention::WaitEvent::Steer);
                    }
                    Admission::Pending
                }
                None if draining => {
                    after_drain = true;
                    Admission::Pending
                }
                // The child's run freed its slot as it ended, between the
                // check above and here: nothing would take the message.
                None if child => {
                    run_ended = true;
                    Admission::Pending
                }
                None => match queue.claim_next(awaiting) {
                    Some(next) => {
                        let ours = next.client_msg_id == item.client_msg_id;
                        started = slots
                            .claim(
                                self,
                                session_id,
                                SlotKind::Turn,
                                CancellationToken::new(),
                                operation.take(),
                            )
                            .map(|slot| (slot, next));
                        if ours {
                            Admission::Started
                        } else {
                            Admission::Pending
                        }
                    }
                    None => Admission::Pending,
                },
            };
            (outcome, seq)
        };
        if run_ended {
            let _ = queue.remove(&client_msg_id);
            return Err(anyhow!(
                "this agent's run has just ended: send the message again to run it once more"
            ));
        }
        if outcome != Admission::Started {
            publish(&bus, session_id, &queue);
        }
        // Held for a swap's drain: it runs once admission reopens here (the
        // swap was cancelled or rolled back), or on the daemon that comes
        // next, which gets it with the checkpoint.
        if after_drain {
            self.clone().spawn_input_drain(session_id.to_string());
        }
        if let Some((slot, next)) = started {
            self.clone().spawn_queued_turn(session_id, bus, slot, next);
        }
        Ok(admitted(seq, delivery, outcome, note))
    }

    /// Run the hooks that may refuse a prompt. `Err` says why one did.
    async fn screen_prompt(&self, session_id: &str, content: &[ContentBlock]) -> Result<()> {
        let Some(runtime) = self.get_runtime(session_id).await else {
            return Ok(());
        };
        let verdict = runtime
            .hooks
            .prompt_submit(&PromptSubmitCtx {
                session_id: session_id.to_string(),
                text: crate::hooks::prompt_text(content),
                mentions: crate::hooks::mention_paths(content),
                origin: crate::hooks::origin_of(content),
            })
            .await;
        match verdict {
            PromptSubmitResult::Block { reason } => {
                tracing::info!(session_id, reason = %reason, "a hook blocked the prompt");
                Err(anyhow!("The prompt was blocked by a hook: {reason}"))
            }
            _ => Ok(()),
        }
    }

    /// The blocks of a user message: the file mentions and the pictures in
    /// front of the text that refers to them.
    pub async fn user_blocks(
        &self,
        session_id: &str,
        content: String,
        mentions: Vec<MentionPayload>,
        images: Vec<ImageInput>,
    ) -> Result<Vec<ContentBlock>> {
        let mut blocks = self.mention_blocks(session_id, mentions).await;
        blocks.extend(self.image_blocks(session_id, images).await?);
        Ok(assemble_user_blocks(content, blocks))
    }

    /// The messages waiting in the queue of `session_id`, oldest first.
    pub fn queued_inputs(&self, session_id: &str) -> Vec<rb_ipc::QueuedInput> {
        self.inputs
            .get(session_id)
            .map(|queue| queue.list())
            .unwrap_or_default()
    }

    /// The session's waiting messages, as the client that asked sees them.
    pub async fn list_queue(&self, session_id: &str) -> Result<ServerEvent> {
        self.get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let queue = self.session_queue(session_id).await;
        Ok(ServerEvent::InputQueue {
            session_id: session_id.to_string(),
            items: queue.list(),
        })
    }

    /// Replace the text of a waiting message. The reply comes only after
    /// the change is stored: an error says either the edit is not waiting,
    /// or the queue file could not be confirmed to hold it — an unconfirmed
    /// edit is kept but not acknowledged, and sending it again confirms it.
    pub async fn edit_queued(
        &self,
        session_id: &str,
        client_msg_id: &str,
        content: String,
        mentions: Vec<MentionPayload>,
        images: Vec<ImageInput>,
    ) -> Result<ServerEvent> {
        let _operation = self.admit_operation()?;
        if content.trim().is_empty() {
            return Err(anyhow!("the message is empty"));
        }
        let queue = self.session_queue(session_id).await;
        let owner_text = content.clone();
        let blocks = self
            .user_blocks(session_id, content, mentions, images)
            .await?;
        self.screen_prompt(session_id, &blocks).await?;
        match queue
            .edit(client_msg_id, blocks, owner_text)
            .map_err(|e| anyhow!("could not edit the message: {e}"))?
        {
            Edited::Done => {}
            Edited::Missing => return Err(not_waiting(client_msg_id)),
            Edited::Uncertain { message } => {
                return Err(anyhow!(
                    "the edit is kept, but the queue file is not confirmed to hold it \
                     ({message}); send the edit again to confirm it"
                ));
            }
        }
        if let Some(bus) = self.get_bus(session_id).await {
            publish(&bus, session_id, &queue);
        }
        Ok(ServerEvent::InputQueue {
            session_id: session_id.to_string(),
            items: queue.list(),
        })
    }

    /// Take a waiting message out of the queue. The reply comes only after
    /// the removal is stored: an error says either the message is not
    /// waiting, or the queue file could not be confirmed to hold its
    /// removal — the message stays out either way, and asking again
    /// confirms it.
    pub async fn remove_queued(
        &self,
        session_id: &str,
        client_msg_id: &str,
    ) -> Result<ServerEvent> {
        let _operation = self.admit_operation()?;
        let queue = self.session_queue(session_id).await;
        let item = match queue
            .remove(client_msg_id)
            .map_err(|e| anyhow!("could not remove the message: {e}"))?
        {
            Removed::Out(item) => item,
            Removed::Missing => return Err(not_waiting(client_msg_id)),
            Removed::Uncertain { message } => {
                return Err(anyhow!(
                    "the message is out of the queue, but the queue file is not confirmed \
                     to hold its removal ({message}); take it out again to confirm it"
                ));
            }
        };
        if let Some(bus) = self.get_bus(session_id).await {
            publish(&bus, session_id, &queue);
        }
        Ok(ServerEvent::InputRemoved {
            session_id: session_id.to_string(),
            item: item.view(),
        })
    }

    /// Select the oldest waiting input and interrupt the current turn. The
    /// slot and selection are atomic with admission and turn completion; an
    /// idle session starts the selected input directly instead.
    pub async fn interrupt_for_queue(
        self: &Arc<Self>,
        session_id: &str,
        transition_id: Option<&str>,
    ) -> Result<()> {
        let operation = self.admit_operation()?;
        self.get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let queue = self.session_queue(session_id).await;
        let bus = self
            .get_bus(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let mut started = None;
        {
            let mut slots = self.turn_slots.lock();
            let Some(waiting) = queue.prioritize_oldest(transition_id) else {
                return Ok(());
            };
            if let Some(token) = slots.token(session_id) {
                bus.send(ServerEvent::TurnCancelled {
                    session_id: session_id.to_string(),
                });
                token.cancel();
            } else if waiting
                && !self.spawns.is_child_session(session_id)
                && let Some(item) = queue.claim_next(false)
            {
                started = slots
                    .claim(
                        self,
                        session_id,
                        SlotKind::Turn,
                        CancellationToken::new(),
                        Some(operation),
                    )
                    .map(|slot| (slot, item));
            }
        }
        if let Some((slot, item)) = started {
            self.clone().spawn_queued_turn(session_id, bus, slot, item);
        }
        Ok(())
    }

    /// Start a turn with the oldest waiting message when the session is
    /// idle. Returns whether one started.
    pub async fn run_queue(self: &Arc<Self>, session_id: &str) -> Result<bool> {
        let _operation = self.admit_operation()?;
        self.get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        Ok(self.clone().try_drain_input(session_id).await)
    }

    /// Fire and forget: start the next waiting message's turn when the
    /// session is idle. A turn calls this after it frees its slot.
    pub(crate) fn spawn_input_drain(self: Arc<Self>, session_id: String) {
        // The task holds no strong handle until it drains: an engine its
        // owner dropped, or one parked behind a swap's fence, is not kept
        // alive for it, nor the session locks its store holds.
        let engine = crate::engine_ref::WeakEngine::new(&self);
        let lifecycle = self.lifecycle.clone();
        drop(self);
        tokio::spawn(async move {
            lifecycle.wait_open().await;
            let Some(engine) = engine.upgrade() else {
                return;
            };
            engine.try_drain_input(&session_id).await;
        });
    }

    /// Start a turn with the next waiting message, when the session is idle
    /// and nothing holds the message back. Returns whether a turn started.
    pub(crate) async fn try_drain_input(self: Arc<Self>, session_id: &str) -> bool {
        // A child's run drains its own queue (`next_child_turn`).
        if self.spawns.is_child_session(session_id) {
            return false;
        }
        let Ok(operation) = self.admit_start() else {
            self.clone().spawn_input_drain(session_id.to_string());
            return false;
        };
        let Some(queue) = self.inputs.get(session_id) else {
            return false;
        };
        let awaiting = self.session_awaiting_approval(session_id).await;
        if !queue.has_startable(awaiting) {
            return false;
        }
        let Some(bus) = self.get_bus(session_id).await else {
            return false;
        };
        let (slot, item) = {
            let mut slots = self.turn_slots.lock();
            if slots.token(session_id).is_some() {
                return false;
            }
            let Some(item) = queue.claim_next(awaiting) else {
                return false;
            };
            let Some(slot) = slots.claim(
                &self,
                session_id,
                SlotKind::Turn,
                CancellationToken::new(),
                Some(operation),
            ) else {
                return false;
            };
            (slot, item)
        };
        // Runs on a task of its own: the turn it starts ends in a drain of
        // its own, which would otherwise nest without end.
        self.spawn_queued_turn(session_id, bus, slot, item);
        true
    }

    /// The transcript holds the message that starts a turn: it leaves the
    /// queue, and the session's clients hear it was delivered, in the order
    /// of the turn's events.
    pub(crate) async fn deliver_queued(
        &self,
        session_id: &str,
        item: &QueueItem,
        sink: &UnboundedSender<ServerEvent>,
    ) {
        let queue = self.session_queue(session_id).await;
        queue.settle(std::slice::from_ref(&item.message_id));
        let items = queue.list();
        let waiting = u32::try_from(items.len()).unwrap_or(u32::MAX);
        let _ = sink.send(ServerEvent::InputDelivered {
            session_id: session_id.to_string(),
            client_msg_id: item.client_msg_id.clone(),
            seq: item.seq,
            delivery: item.delivery,
            starts_turn: true,
        });
        let _ = sink.send(ServerEvent::InputQueue {
            session_id: session_id.to_string(),
            items,
        });
        self.update_status(session_id, |status| status.set_queued_inputs(waiting))
            .await;
    }

    fn spawn_queued_turn(
        self: Arc<Self>,
        session_id: &str,
        bus: Arc<SessionBus>,
        slot: TurnSlot,
        item: QueueItem,
    ) {
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            TurnRunner::new(self)
                .run(session_id, bus, slot, TurnWork::Queued(item))
                .await;
        });
    }

    /// The turn a queued message starts: the message is the turn's first,
    /// and leaves the queue once the transcript holds it ([`deliver_queued`]).
    /// A message the turn never stored (it could not start) is dropped, and
    /// the error reaches the clients: it would only fail again.
    ///
    /// [`deliver_queued`]: Engine::deliver_queued
    pub(crate) async fn run_queued_turn(
        self: Arc<Self>,
        session_id: &str,
        item: QueueItem,
        sink: UnboundedSender<ServerEvent>,
        cancel_token: CancellationToken,
        mut turn: TurnMeta,
    ) -> Result<Option<ServerEvent>> {
        turn.origin = crate::hooks::origin_of(&item.content);
        let message_id = item.message_id.clone();
        let queue = self.session_queue(session_id).await;
        let result = self
            .clone()
            .run_user_turn(
                session_id,
                item.content.clone(),
                Some(item),
                None,
                sink.clone(),
                cancel_token,
                turn,
            )
            .await;
        if !queue.settle(std::slice::from_ref(&message_id)).is_empty() {
            tracing::warn!(
                session_id,
                "a queued message could not start a turn: dropped"
            );
            if let Some(bus) = self.get_bus(session_id).await {
                publish(&bus, session_id, &queue);
            }
        }
        result
    }
}

/// A message admitted but held from turns until its admission holds the turn
/// lock. Dropped before that (the request was cancelled), it lets turns take
/// the message and asks for a drain, so the message is not left unstarted.
pub(super) struct Held<'a> {
    pub(super) engine: &'a Arc<Engine>,
    pub(super) session_id: &'a str,
    pub(super) queue: &'a SessionQueue,
    pub(super) message_id: Option<String>,
}

impl Held<'_> {
    /// The caller holds the turn lock: turns may take the message now.
    fn release(mut self) {
        if let Some(id) = self.message_id.take() {
            self.queue.release(&id);
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let Some(id) = self.message_id.take() else {
            return;
        };
        self.queue.release(&id);
        if tokio::runtime::Handle::try_current().is_ok() {
            self.engine
                .clone()
                .spawn_input_drain(self.session_id.to_string());
        }
    }
}

fn not_waiting(client_msg_id: &str) -> anyhow::Error {
    anyhow!("message {client_msg_id} is not waiting: it was delivered, or is being delivered")
}
