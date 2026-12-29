//! A session's queue of user input: the messages a client sent while a turn
//! ran (and the ones a stopped turn leaves), kept in admission order and on
//! disk beside the session, so a daemon restart loses none of them.
//!
//! The queue holds three kinds of waiting message (`Delivery`):
//!
//! - a `Steer` joins the running turn at its next provider request
//!   ([`SteerView`] hands it to the turn's delivery point);
//! - a `Queue` message and a steer that missed its turn start a turn of their
//!   own when the running one ends, the oldest first;
//! - an `Interrupt` stops the running turn and starts the next one.
//!
//! A message leaves the queue only after the saved transcript holds it. It
//! has its transcript id from the moment it is admitted, so a daemon that
//! restarted between the save and the removal sees the message is stored and
//! forgets it (see [`SessionQueue::load`]).
//!
//! Admission is idempotent by `client_msg_id`: the queue remembers the last
//! [`SEEN_KEPT`] ids it admitted, delivered or not.
//!
//! Taking a message back or editing one is durable the same way: the change
//! is stored by one write, and a write that failed before it could replace
//! the file leaves the queue exactly as it was. A write that replaced the
//! file but was not confirmed durable keeps the change in memory and blocks
//! every claim until a retry of the same change confirms it — the daemon
//! cannot know which state a crash would leave, so it delivers neither.
//!
//! What survives a crash, and what does not need to:
//!
//! - Every write replaces the whole file through a synced temp file and a
//!   rename, so a crash leaves the old queue or the new one, never a torn
//!   file a load would fault on.
//! - An admission, an edit and a removal are durable (the directory is
//!   synced too) before the client hears they are stored.
//! - A settlement (the transcript holds a message), an Escape selection and
//!   a load's trim are not synced to the directory. Their writes were best
//!   effort already (a failure is only logged), and the next durable write
//!   or any sync of the session directory carries them. A crash that loses
//!   one leaves the earlier queue, which [`SessionQueue::load`] reconciles
//!   against the transcript.
//!
//! An admission is stored before the caller takes the global turn lock, so
//! its two fsyncs no longer run under that lock. They do run under this
//! queue's own mutex: a submit or a drain that holds the turn lock and asks
//! this session's queue for its next message waits for an admission in
//! flight, and holds up every session's turn changes while it waits. Other
//! sessions' admissions never block on it.
//!
//! Until the caller holds the turn lock and releases it
//! ([`SessionQueue::release`]), the message is held: listed, but no turn can
//! claim it, so the slot and what a turn can take still change together. A
//! held message is also a barrier: turns see only the messages admitted
//! before the oldest held one, so a later admission that reaches the lock
//! first never starts ahead of it.

use rb_agent::inject::{SteerMessage, SteerQueue};
use rb_ipc::{Delivery, QueuedInput, ServerEvent};
use rb_schema::transcript::ContentBlock;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// The queue file's format. Other versions remain faulted in place.
const FILE_VERSION: u32 = 1;
/// Admitted ids the queue remembers, for the repeat check.
const SEEN_KEPT: usize = 512;
/// Messages one session may have waiting. Every change rewrites the file, so
/// a client that sends without end must not grow what each change costs.
pub(crate) const MAX_WAITING: usize = 64;
/// Pull-back receipts kept for retries after a lost reply or daemon restart.
const REMOVED_KEPT: usize = 64;

/// One waiting message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueueItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagrams: Option<rb_ipc::Diagrams>,
    pub client_msg_id: String,
    pub seq: u64,
    /// The id the message gets in the transcript.
    pub message_id: String,
    /// As admitted. A steer sent to a turn that cannot take one is admitted
    /// as a queued message.
    pub delivery: Delivery,
    pub content: Vec<ContentBlock>,
    /// Original owner text, captured before mention expansion. Absent on
    /// queues written before trusted admission was introduced.
    #[serde(default)]
    pub owner_text: Option<String>,
    /// The client that sent it.
    pub from: String,
    pub created_at: u64,
    /// Esc selected this message to run next, ahead of later interrupts.
    #[serde(default)]
    urgent: bool,
    /// A turn is taking the message right now: it can no longer be edited or
    /// removed. Not saved. A restart or the end of the turn clears it.
    #[serde(skip)]
    claimed: bool,
}

impl QueueItem {
    pub(crate) fn new(
        client_msg_id: String,
        seq: u64,
        delivery: Delivery,
        content: Vec<ContentBlock>,
        from: String,
    ) -> Self {
        Self {
            client_msg_id,
            seq,
            message_id: uuid::Uuid::new_v4().to_string(),
            delivery,
            content,
            diagrams: None,
            owner_text: None,
            from,
            created_at: rb_schema::transcript::now_unix(),
            urgent: false,
            claimed: false,
        }
    }

    /// What was typed: the text blocks, mentions left out.
    pub(crate) fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(crate) fn view(&self) -> QueuedInput {
        QueuedInput {
            client_msg_id: self.client_msg_id.clone(),
            seq: self.seq,
            delivery: self.delivery,
            text: self.text(),
            images: rb_agent::images::attached_images(&self.content),
            from: self.from.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Seen {
    id: String,
    seq: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(skip)]
    fault: Option<String>,
    /// A write that replaced the file but was not confirmed durable. While
    /// one waits, nothing is claimed and no other change is stored.
    #[serde(skip)]
    unresolved: Option<Unresolved>,
    #[serde(default)]
    next_seq: u64,
    /// Advances when the owner admits or edits input; reviews made against an
    /// older snapshot cannot authorize execution after a live steer.
    #[serde(default)]
    auth_revision: u64,
    #[serde(default)]
    seen: VecDeque<Seen>,
    #[serde(default)]
    items: Vec<QueueItem>,
    #[serde(default)]
    removed: VecDeque<QueueItem>,
    /// An Escape transition is consumed only once, even if its next turn starts.
    #[serde(skip)]
    last_interrupt_id: Option<String>,
    /// Transcript ids of messages stored but not yet released to turns: their
    /// admission has not reached the turn lock. Not saved.
    #[serde(skip)]
    held: Vec<String>,
}

impl State {
    /// How many messages, oldest first, turns may see: those admitted before
    /// the oldest held one.
    fn visible(&self) -> usize {
        self.items
            .iter()
            .position(|item| self.held.contains(&item.message_id))
            .unwrap_or(self.items.len())
    }
}

#[derive(Serialize, Deserialize)]
struct File {
    v: u32,
    #[serde(flatten)]
    state: State,
}

/// What admitting a message found.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Admitted {
    /// The message is stored, on disk. This is it.
    Fresh(QueueItem),
    /// The id was admitted before, at this place in the order.
    Repeat { seq: u64 },
    /// Replacement succeeded, but durability has not been confirmed.
    Uncertain { message: String },
}

/// A queue write that replaced the file but was not confirmed durable. One
/// unresolved write blocks every claim and every other change until a retry
/// confirms it: the daemon cannot know which state a crash would leave, so
/// it must not deliver anything the file may not hold.
#[derive(Clone, Debug)]
enum Unresolved {
    /// An admitted message.
    Admitted(String),
    /// An edited message.
    Edited(String),
    /// A removed message. It is kept out of the waiting list and answered
    /// with, until the removal is confirmed.
    Removed(String, QueueItem),
}

impl Unresolved {
    fn id(&self) -> &str {
        match self {
            Unresolved::Admitted(id) | Unresolved::Edited(id) | Unresolved::Removed(id, _) => id,
        }
    }
}

/// What taking a waiting message out found.
#[derive(Debug, PartialEq)]
pub(crate) enum Removed {
    /// Taken out and stored.
    Out(QueueItem),
    /// Not waiting, or a turn is taking it.
    Missing,
    /// The message is out, but the write that stored the removal is not
    /// confirmed durable. The queue stays blocked until the same removal
    /// is asked for again and confirms it.
    Uncertain { message: String },
}

/// What replacing a waiting message's content found.
#[derive(Debug, PartialEq)]
pub(crate) enum Edited {
    /// Replaced and stored.
    Done,
    /// Not waiting, or a turn is taking it.
    Missing,
    /// The replacement stands in memory, but the write that stored it is
    /// not confirmed durable. The queue stays blocked until the same edit
    /// is sent again and confirms it.
    Uncertain { message: String },
}

/// The queue of one session.
#[derive(Debug)]
pub(crate) struct SessionQueue {
    /// `queue.json` in the session's directory; `None` is for in-memory tests.
    path: Option<PathBuf>,
    state: Mutex<State>,
    /// Told when a message becomes one a turn may take: news for the
    /// session.
    on_push: PushHook,
}

/// What a queue tells when it takes news.
#[derive(Default)]
struct PushHook(Mutex<Option<Arc<dyn Fn() + Send + Sync>>>);

impl std::fmt::Debug for PushHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PushHook")
    }
}

impl PushHook {
    fn set(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    fn call(&self) {
        let hook = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(hook) = hook {
            hook();
        }
    }
}

impl SessionQueue {
    /// An empty queue that is kept at `path`.
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            state: Mutex::new(State {
                next_seq: 1,
                auth_revision: 0,
                ..State::default()
            }),
            on_push: PushHook::default(),
        }
    }

    /// Tell `on_push` whenever a message becomes one a turn may take.
    pub(crate) fn set_on_push(&self, on_push: Arc<dyn Fn() + Send + Sync>) {
        self.on_push.set(on_push);
    }

    /// The queue saved at `path`, without the messages the transcript holds
    /// already. Unreadable or foreign files stay faulted and untouched.
    pub(crate) fn load(path: PathBuf, stored: &HashSet<&str>) -> Self {
        let queue = Self::new(Some(path.clone()));
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return queue,
            Err(e) => {
                queue.lock().fault = Some(format!("could not read input queue: {e}"));
                return queue;
            }
        };
        let file: File = match serde_json::from_str(&text) {
            Ok(file) => file,
            Err(e) => {
                queue.lock().fault = Some(format!("damaged input queue: {e}"));
                return queue;
            }
        };
        if file.v != FILE_VERSION {
            queue.lock().fault = Some(format!("unsupported input queue version: {}", file.v));
            return queue;
        }
        let mut state = file.state;
        if let Err(e) = queue.confirm_durable() {
            state.fault = Some(format!("could not confirm input queue durability: {e}"));
        }
        let before = state.items.len();
        state
            .items
            .retain(|item| !stored.contains(item.message_id.as_str()));
        let top = state
            .items
            .iter()
            .map(|item| item.seq)
            .chain(state.seen.iter().map(|seen| seen.seq))
            .max()
            .unwrap_or(0);
        state.next_seq = state.next_seq.max(top + 1);
        let changed = state.items.len() != before;
        *queue.lock() = state;
        if changed {
            queue.save(&queue.lock());
        }
        queue
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Persist a best-effort change (see the module's notes) without
    /// overwriting a faulted queue. The directory is not synced.
    fn save(&self, state: &State) {
        if let Err(e) = self.write_state(state, false) {
            tracing::warn!(error = %e.error, "could not save the input queue");
        }
    }

    /// Persist a change the caller reports as stored: durable on `Ok`.
    fn save_checked(&self, state: &State) -> Result<(), WriteFailure> {
        self.write_state(state, true)
    }

    fn write_state(&self, state: &State, durable: bool) -> Result<(), WriteFailure> {
        if let Some(reason) = &state.fault {
            return Err(std::io::Error::other(reason.clone()).into());
        }
        if state.unresolved.is_some() {
            return Err(std::io::Error::other("input queue durability is unresolved").into());
        }
        let Some(path) = &self.path else {
            return Ok(());
        };
        let dir = path
            .parent()
            .ok_or_else(|| std::io::Error::other("queue has no parent"))?;
        if !dir.is_dir() {
            return Err(std::io::Error::other("queue parent directory does not exist").into());
        }
        let file = File {
            v: FILE_VERSION,
            state: State {
                next_seq: state.next_seq,
                auth_revision: state.auth_revision,
                seen: state.seen.clone(),
                items: state.items.clone(),
                removed: state.removed.clone(),
                last_interrupt_id: None,
                fault: None,
                unresolved: None,
                held: Vec::new(),
            },
        };
        serde_json::to_vec(&file)
            .map_err(|e| WriteFailure::from(std::io::Error::other(e)))
            .and_then(|bytes| write_atomically(dir, path, &bytes, durable))
    }

    pub(crate) fn flush_durable(&self) -> std::io::Result<()> {
        self.save_checked(&self.lock()).map_err(|e| e.error)
    }

    /// The place `client_msg_id` has in the admission order, when it was
    /// admitted before.
    #[cfg(test)]
    pub(crate) fn seen(&self, client_msg_id: &str) -> Option<u64> {
        self.lock()
            .seen
            .iter()
            .find(|seen| seen.id == client_msg_id)
            .map(|seen| seen.seq)
    }

    pub(crate) fn auth_revision(&self) -> u64 {
        self.lock().auth_revision
    }

    /// Admit a message under `client_msg_id`: its place in the admission
    /// order, the id itself and the message are stored by one write, so no
    /// state exists where the daemon remembers the id without the message
    /// behind it — a restart in between would answer every retry as a
    /// duplicate of a message nobody holds.
    ///
    /// `Err` says the message could not be stored. Nothing was admitted
    /// then, and the id stays free, so a client that shows the error may
    /// send the same one again.
    #[cfg(test)]
    pub(crate) fn admit(
        &self,
        client_msg_id: &str,
        delivery: Delivery,
        content: Vec<ContentBlock>,
        from: String,
        owner_text: Option<String>,
    ) -> std::io::Result<Admitted> {
        let admitted = self.admit_held(client_msg_id, delivery, content, from, owner_text, None)?;
        if let Admitted::Fresh(item) = &admitted {
            self.release(&item.message_id);
        }
        Ok(admitted)
    }

    /// [`SessionQueue::admit`], leaving a fresh message held: no turn takes
    /// it before [`SessionQueue::release`].
    pub(crate) fn admit_held(
        &self,
        client_msg_id: &str,
        delivery: Delivery,
        content: Vec<ContentBlock>,
        from: String,
        owner_text: Option<String>,
        diagrams: Option<rb_ipc::Diagrams>,
    ) -> std::io::Result<Admitted> {
        let mut state = self.lock();
        if let Some(result) = self.retry_locked(&mut state, client_msg_id)? {
            return Ok(result);
        }
        let before = state.clone();
        if state.items.len() >= MAX_WAITING {
            return Err(std::io::Error::other(format!(
                "{MAX_WAITING} messages wait for this session already: let a turn take some, or \
                 take some back"
            )));
        }
        let seq = state.next_seq;
        let mut item = QueueItem::new(client_msg_id.to_string(), seq, delivery, content, from);
        item.owner_text = owner_text;
        item.diagrams = diagrams;
        state.next_seq += 1;
        state.auth_revision = state.auth_revision.wrapping_add(1);
        state.seen.push_back(Seen {
            id: client_msg_id.to_string(),
            seq,
        });
        while state.seen.len() > SEEN_KEPT {
            state.seen.pop_front();
        }
        state
            .removed
            .retain(|removed| removed.client_msg_id != client_msg_id);
        state.items.push(item.clone());
        if let Err(e) = self.save_checked(&state) {
            if e.replaced {
                state.unresolved = Some(Unresolved::Admitted(client_msg_id.to_string()));
                state.held.push(item.message_id);
                return Ok(Admitted::Uncertain {
                    message: e.error.to_string(),
                });
            }
            *state = before;
            return Err(e.error);
        }
        state.held.push(item.message_id.clone());
        Ok(Admitted::Fresh(item))
    }

    /// Let turns take the held message `message_id`. The caller holds the
    /// turn lock, so a turn that ends now either sees the message or has
    /// freed its slot for the caller to start one.
    pub(crate) fn release(&self, message_id: &str) {
        self.lock().held.retain(|id| id != message_id);
        self.on_push.call();
    }

    fn confirm_durable(&self) -> std::io::Result<()> {
        if let Some(path) = &self.path {
            std::fs::File::open(path)?.sync_all()?;
            fail_at(WriteStage::DirectorySync)?;
            std::fs::File::open(path.parent().unwrap())?.sync_all()?;
        }
        Ok(())
    }

    pub(crate) fn retry(&self, id: &str) -> std::io::Result<Option<Admitted>> {
        self.retry_locked(&mut self.lock(), id)
    }

    fn retry_locked(&self, state: &mut State, id: &str) -> std::io::Result<Option<Admitted>> {
        if let Some(reason) = &state.fault {
            return Err(std::io::Error::other(reason.clone()));
        }
        if let Some(unresolved) = state.unresolved.clone() {
            if unresolved.id() != id {
                return Err(std::io::Error::other(
                    "retry the unresolved input before sending another",
                ));
            }
            if !matches!(unresolved, Unresolved::Admitted(_)) {
                return Ok(Some(Admitted::Uncertain {
                    message: "retry the unresolved edit or removal before resubmitting this input"
                        .to_string(),
                }));
            }
            if let Err(message) = self.reconcile_locked(state, &unresolved) {
                return Ok(Some(Admitted::Uncertain { message }));
            }
            return Ok(stored(state, id).or_else(|| repeat_of(state, id)));
        }
        Ok(repeat_of(state, id))
    }

    /// Confirm that an unresolved write reached the disk, then persist what
    /// changed in memory while the queue was blocked. `Err` leaves the write
    /// unresolved; its message says why. Only after `Ok` may claims and
    /// other changes resume.
    fn reconcile_locked(&self, state: &mut State, unresolved: &Unresolved) -> Result<(), String> {
        if let Err(e) = self.confirm_durable() {
            return Err(e.to_string());
        }
        state.unresolved = None;
        // A running turn may have settled older claimed inputs while the
        // queue was blocked. Persist that reconciliation before claims can
        // resume, rather than syncing an older queue snapshot alone.
        if let Err(e) = self.save_checked(state) {
            state.unresolved = Some(unresolved.clone());
            return Err(e.error.to_string());
        }
        Ok(())
    }

    /// How many messages wait.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().items.len()
    }

    /// The waiting messages, in admission order.
    pub(crate) fn list(&self) -> Vec<QueuedInput> {
        self.lock().items.iter().map(QueueItem::view).collect()
    }

    /// The message that starts the next turn, marked as taken: an interrupt
    /// first, then the oldest. While a tool approval waits only an
    /// interrupt may start a turn, because the open calls must be answered
    /// before anything follows them.
    pub(crate) fn claim_next(&self, awaiting_approval: bool) -> Option<QueueItem> {
        let mut state = self.lock();
        if state.fault.is_some() || state.unresolved.is_some() {
            return None;
        }
        let visible = &state.items[..state.visible()];
        let at = visible
            .iter()
            .position(|item| !item.claimed && item.urgent)
            .or_else(|| {
                visible
                    .iter()
                    .position(|item| !item.claimed && item.delivery == Delivery::Interrupt)
            })
            .or_else(|| {
                if awaiting_approval {
                    return None;
                }
                visible.iter().position(|item| !item.claimed)
            })?;
        state.items[at].claimed = true;
        Some(state.items[at].clone())
    }

    /// Make the oldest unclaimed message the next turn, without changing its
    /// delivery metadata or removing its attachments from the queue.
    pub(crate) fn prioritize_oldest(&self, transition_id: Option<&str>) -> Option<bool> {
        let mut state = self.lock();
        if state.fault.is_some() || state.unresolved.is_some() {
            return None;
        }
        if let Some(id) = transition_id {
            if state.last_interrupt_id.as_deref() == Some(id) {
                return None;
            }
            state.last_interrupt_id = Some(id.to_string());
        }
        let visible = state.visible();
        let Some(item) = state.items[..visible].iter_mut().find(|item| !item.claimed) else {
            return Some(false);
        };
        if !item.urgent {
            item.urgent = true;
            self.save(&state);
        }
        Some(true)
    }

    /// Whether a message that starts a turn waits.
    pub(crate) fn has_startable(&self, awaiting_approval: bool) -> bool {
        let state = self.lock();
        if state.fault.is_some() || state.unresolved.is_some() {
            return false;
        }
        state.items[..state.visible()].iter().any(|item| {
            !item.claimed
                && (!awaiting_approval || item.urgent || item.delivery == Delivery::Interrupt)
        })
    }

    /// The messages the running turn takes, marked as taken.
    fn claim_steers(&self) -> Vec<SteerMessage> {
        let mut state = self.lock();
        if state.fault.is_some() || state.unresolved.is_some() {
            return Vec::new();
        }
        let visible = state.visible();
        state.items[..visible]
            .iter_mut()
            .filter(|item| item.delivery == Delivery::Steer && !item.urgent && !item.claimed)
            .map(|item| {
                item.claimed = true;
                SteerMessage {
                    message_id: item.message_id.clone(),
                    content: item.content.clone(),
                    owner_text: item.owner_text.clone(),
                }
            })
            .collect()
    }

    pub(crate) fn has_steers(&self) -> bool {
        let state = self.lock();
        if state.fault.is_some() || state.unresolved.is_some() {
            return false;
        }
        state.items[..state.visible()]
            .iter()
            .any(|item| item.delivery == Delivery::Steer && !item.urgent && !item.claimed)
    }

    /// Whether a message waits for the running turn to end: one that is not
    /// a steer the turn takes, or a steer moved to the front.
    pub(crate) fn has_queued(&self) -> bool {
        let state = self.lock();
        if state.fault.is_some() || state.unresolved.is_some() {
            return false;
        }
        state.items[..state.visible()]
            .iter()
            .any(|item| !item.claimed && (item.delivery != Delivery::Steer || item.urgent))
    }

    /// The messages the transcript holds now leave the queue. Returns them.
    pub(crate) fn settle(&self, message_ids: &[String]) -> Vec<QueueItem> {
        let mut state = self.lock();
        if state.fault.is_some() {
            return Vec::new();
        }
        let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut state.items)
            .into_iter()
            .partition(|item| message_ids.contains(&item.message_id));
        state.items = kept;
        if !gone.is_empty() && state.unresolved.is_none() {
            self.save(&state);
        }
        gone
    }

    /// Release what a turn that ended took without storing: those messages
    /// wait for the next turn.
    pub(crate) fn release_claims(&self) {
        for item in &mut self.lock().items {
            item.claimed = false;
        }
    }

    /// Take a waiting message out.
    ///
    /// `Err` says the removal could not be stored: nothing changed, and the
    /// message waits as it did. `Missing` says it is not waiting or a turn
    /// is taking it. `Uncertain` says the message is out but the write that
    /// stored the removal is not confirmed durable: the queue stays blocked
    /// until the same removal is asked for again and confirms it, and a
    /// resend of the id never brings the message back.
    pub(crate) fn remove(&self, client_msg_id: &str) -> Result<Removed, std::io::Error> {
        let mut state = self.lock();
        if let Some(reason) = state.fault.clone() {
            return Err(std::io::Error::other(reason));
        }
        if let Some(unresolved) = state.unresolved.clone() {
            if matches!(&unresolved, Unresolved::Removed(id, _) if id == client_msg_id) {
                // The retry of a removal that was never confirmed: the
                // message stays out, and a confirmed retry answers with the
                // same message the first one took.
                if let Err(message) = self.reconcile_locked(&mut state, &unresolved) {
                    return Ok(Removed::Uncertain { message });
                }
                let Unresolved::Removed(_, item) = unresolved else {
                    unreachable!("checked above");
                };
                return Ok(Removed::Out(item));
            }
            return Err(std::io::Error::other(
                "retry the unresolved input before sending another",
            ));
        }
        let Some(at) = state
            .items
            .iter()
            .position(|item| item.client_msg_id == client_msg_id && !item.claimed)
        else {
            return Ok(state
                .removed
                .iter()
                .find(|item| item.client_msg_id == client_msg_id)
                .cloned()
                .map(Removed::Out)
                .unwrap_or(Removed::Missing));
        };
        let before = state.clone();
        let item = state.items.remove(at);
        state.removed.push_back(item.clone());
        while state.removed.len() > REMOVED_KEPT {
            state.removed.pop_front();
        }
        match self.save_checked(&state) {
            Ok(()) => Ok(Removed::Out(item)),
            Err(e) if e.replaced => {
                state.unresolved = Some(Unresolved::Removed(client_msg_id.to_string(), item));
                Ok(Removed::Uncertain {
                    message: e.error.to_string(),
                })
            }
            Err(e) => {
                *state = before;
                Err(e.error)
            }
        }
    }

    /// Replace a waiting message's content.
    ///
    /// `Err` says the replacement could not be stored: nothing changed, the
    /// auth revision included. `Missing` says it is not waiting or a turn
    /// is taking it. `Uncertain` says the replacement stands in memory but
    /// its storage is not confirmed durable: the queue stays blocked until
    /// the same edit is sent again and confirms it.
    pub(crate) fn edit(
        &self,
        client_msg_id: &str,
        content: Vec<ContentBlock>,
        owner_text: String,
    ) -> Result<Edited, std::io::Error> {
        let mut state = self.lock();
        if let Some(reason) = state.fault.clone() {
            return Err(std::io::Error::other(reason));
        }
        if let Some(unresolved) = state.unresolved.clone() {
            if unresolved.id() != client_msg_id || !matches!(unresolved, Unresolved::Edited(_)) {
                return Err(std::io::Error::other(
                    "retry the unresolved input before sending another",
                ));
            }
            // The retry of an edit that was never confirmed: reconcile what
            // it left, then store this edit over it.
            if let Err(message) = self.reconcile_locked(&mut state, &unresolved) {
                return Ok(Edited::Uncertain { message });
            }
        }
        let Some(at) = state
            .items
            .iter()
            .position(|item| item.client_msg_id == client_msg_id && !item.claimed)
        else {
            return Ok(Edited::Missing);
        };
        let before = state.clone();
        let item = &mut state.items[at];
        item.content = content;
        item.owner_text = Some(owner_text);
        state.auth_revision = state.auth_revision.wrapping_add(1);
        match self.save_checked(&state) {
            Ok(()) => Ok(Edited::Done),
            Err(e) if e.replaced => {
                state.unresolved = Some(Unresolved::Edited(client_msg_id.to_string()));
                Ok(Edited::Uncertain {
                    message: e.error.to_string(),
                })
            }
            Err(e) => {
                *state = before;
                Err(e.error)
            }
        }
    }
}

#[derive(Debug)]
struct WriteFailure {
    error: std::io::Error,
    replaced: bool,
}

impl From<std::io::Error> for WriteFailure {
    fn from(error: std::io::Error) -> Self {
        Self {
            error,
            replaced: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum WriteStage {
    Prewrite,
    Rename,
    DirectorySync,
}

#[cfg(test)]
thread_local! {
    static WRITE_FAILURE: std::cell::Cell<Option<WriteStage>> = const { std::cell::Cell::new(None) };
    /// Queue files this thread replaced, and the directory syncs among them.
    static WRITES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static DIRECTORY_SYNCS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn fail_at(stage: WriteStage) -> std::io::Result<()> {
    #[cfg(test)]
    if WRITE_FAILURE.get() == Some(stage) {
        return Err(std::io::Error::other("injected queue write failure"));
    }
    let _ = stage;
    Ok(())
}

/// The waiting message `id` still is, for the retry that confirmed it.
fn stored(state: &State, id: &str) -> Option<Admitted> {
    state
        .items
        .iter()
        .find(|item| item.client_msg_id == id)
        .map(|item| Admitted::Fresh(item.clone()))
}

/// The place `id` has in the admission order, when it was admitted before.
fn repeat_of(state: &State, id: &str) -> Option<Admitted> {
    state
        .seen
        .iter()
        .find(|seen| seen.id == id)
        .map(|seen| Admitted::Repeat { seq: seen.seq })
}

/// Replace `path` with `bytes` through a synced temp file. `durable` also
/// syncs the directory, so the rename itself survives a crash.
fn write_atomically(
    dir: &Path,
    path: &Path,
    bytes: &[u8],
    durable: bool,
) -> Result<(), WriteFailure> {
    fail_at(WriteStage::Prewrite)?;
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("queue")
    ));
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fail_at(WriteStage::Rename)?;
    std::fs::rename(&tmp, path)?;
    #[cfg(test)]
    WRITES.set(WRITES.get() + 1);
    if !durable {
        return Ok(());
    }
    #[cfg(test)]
    DIRECTORY_SYNCS.set(DIRECTORY_SYNCS.get() + 1);
    fail_at(WriteStage::DirectorySync)
        .and_then(|()| std::fs::File::open(dir)?.sync_all())
        .map_err(|error| WriteFailure {
            error,
            replaced: true,
        })
}

/// Every session's queue.
#[derive(Debug, Default)]
pub(crate) struct Queues {
    queues: Mutex<HashMap<String, Arc<SessionQueue>>>,
    /// Sessions whose running turn is a compaction, which has no request to
    /// carry a steer.
    compacting: Mutex<HashSet<String>>,
}

impl Queues {
    pub(crate) fn flush_durable(&self) -> std::io::Result<()> {
        for queue in self
            .queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            queue.flush_durable()?;
        }
        Ok(())
    }
    pub(crate) fn get(&self, session_id: &str) -> Option<Arc<SessionQueue>> {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    /// The queue of `session_id`, or `make()`'s, kept from then on.
    pub(crate) fn get_or_insert_with(
        &self,
        session_id: &str,
        make: impl FnOnce() -> SessionQueue,
    ) -> Arc<SessionQueue> {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(make()))
            .clone()
    }

    /// Replace the queue of `session_id`, for a session loaded from disk.
    pub(crate) fn set(&self, session_id: &str, queue: SessionQueue) -> Arc<SessionQueue> {
        let queue = Arc::new(queue);
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), queue.clone());
        queue
    }

    /// Note that the turn of `session_id` is a compaction, or no longer.
    pub(crate) fn set_compacting(&self, session_id: &str, compacting: bool) {
        let mut set = self.compacting.lock().unwrap_or_else(|e| e.into_inner());
        if compacting {
            set.insert(session_id.to_string());
        } else {
            set.remove(session_id);
        }
    }

    pub(crate) fn is_compacting(&self, session_id: &str) -> bool {
        self.compacting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(session_id)
    }

    /// Drop the queue of a session that closed. The file keeps what waits.
    pub(crate) fn forget(&self, session_id: &str) {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }
}

/// Tell every client of the session what the queue holds now, and the
/// status line how many messages wait.
pub(crate) fn publish(bus: &crate::bus::SessionBus, session_id: &str, queue: &SessionQueue) {
    let items = queue.list();
    let waiting = u32::try_from(items.len()).unwrap_or(u32::MAX);
    bus.send(ServerEvent::InputQueue {
        session_id: session_id.to_string(),
        items,
    });
    bus.update_status(|status| status.set_queued_inputs(waiting));
}

/// What the running turn sees of the queue: the steers it takes at its
/// delivery point.
pub(crate) struct SteerView {
    pub session_id: String,
    pub queue: Arc<SessionQueue>,
    pub bus: Option<Arc<crate::bus::SessionBus>>,
}

impl std::fmt::Debug for SteerView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SteerView")
            .field("session_id", &self.session_id)
            .field("queue", &self.queue)
            .finish_non_exhaustive()
    }
}

impl SteerQueue for SteerView {
    fn pending(&self) -> Vec<SteerMessage> {
        self.queue.claim_steers()
    }

    fn has_pending(&self) -> bool {
        self.queue.has_steers()
    }

    fn has_waiting_input(&self) -> bool {
        self.queue.has_startable(false)
    }

    fn delivered(&self, message_ids: &[String]) {
        let gone = self.queue.settle(message_ids);
        let Some(bus) = &self.bus else { return };
        for item in &gone {
            bus.send(ServerEvent::InputDelivered {
                session_id: self.session_id.clone(),
                client_msg_id: item.client_msg_id.clone(),
                seq: item.seq,
                delivery: item.delivery,
                starts_turn: false,
            });
        }
        if !gone.is_empty() {
            publish(bus, &self.session_id, &self.queue);
        }
    }
}

#[cfg(test)]
#[path = "queue_tests.rs"]
mod tests;
