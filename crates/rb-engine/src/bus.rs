//! Per-session event bus and writer registration.
//!
//! Each open session has one `SessionBus`. Multiple clients may attach
//! to the same bus (e.g. via `rustbucket attach`); every event emitted into the
//! bus is fanned out to all current writers. Exactly one client at a
//! time owns *input* — the second client to attach is read-only.
//!
//! The bus is where a session's events become its protocol 2 stream: each
//! one that belongs to the stream gets the next `seq` and a timestamp, and
//! the most recent ones are kept so a client that lost its connection picks
//! the stream up where it left it. The rest go out as pushes.

use crate::status::StatusTracker;
use rb_ipc::stream::{
    Event, EventMapper, Mapped, SessionEvent, StreamHeader, TurnFacts, TurnResult, Wire,
    unix_ms_now,
};
use rb_ipc::{ClientInfo, ClientKind, ServerEvent, ServerMessage};
use rb_schema::status::StatusSnapshot;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

/// Stream events a bus keeps for a client that resumes after a lost
/// connection. A longer gap gets the transcript instead.
const KEPT_EVENTS: usize = 4096;

/// What a queued frame holds besides its text twice over: the frame, its
/// message, the message's other strings, the channel's slot and malloc's
/// headers. See [`small_frame_cost`].
pub const FRAME_OVERHEAD: usize = 896;

/// A frame whose line is shorter than this counts against a writer's budget
/// for small frames ([`small_frame_cost`]). Longer ones count their line
/// against the bound of large ones.
pub const SMALL_FRAME: usize = 64 * 1024;

/// What a queued frame of `size` line bytes costs a writer's budget for small
/// frames: its text is held twice, in the message and in the line, so twice
/// the line, and [`FRAME_OVERHEAD`]. Nothing for a large frame.
/// `tests/frame_memory.rs` measures a short and a 4 KiB delta and fails when
/// this is below what they hold.
pub fn small_frame_cost(size: usize) -> usize {
    if size < SMALL_FRAME {
        2 * size + FRAME_OVERHEAD
    } else {
        0
    }
}

/// The `sid` the next bus gets: the short name its stream goes by on the
/// socket. Unique among the buses of one daemon.
static NEXT_SID: AtomicU32 = AtomicU32::new(1);

/// The id the next client, hold or observer of any bus gets. Unique across
/// buses, so an id a connection kept for a bus that is gone never names a
/// client of the bus that replaced it.
static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(0);

/// Registration token returned by `attach`. The caller stores the
/// `client_id` so it can detach exactly itself, and `is_input_owner`
/// so the daemon can reject `SendMessage` from non-owners up front.
#[derive(Clone, Copy, Debug)]
pub struct AttachHandle {
    pub client_id: u64,
    pub is_input_owner: bool,
    /// The plugin payloads the session had kept when the client went on its
    /// stream. Those above it reach the client live; see
    /// [`Engine::send_plugin_payloads`]. Zero until the engine sets it.
    pub payload_mark: u64,
}

/// What a bus knows of a client that attaches: what kind of program it is,
/// and the id of its process when it sent one. A bare [`ClientKind`] converts
/// into one without an instance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttachClient {
    pub kind: ClientKind,
    /// The `instance` of the client's `Hello`. It survives the client's
    /// reconnects, which a client id does not.
    pub instance: Option<String>,
    /// The id of the client's process, from its socket, when the daemon
    /// knows it. Two connections of one process are one client to a session.
    pub pid: Option<i32>,
    /// The name the client gave in `Hello`.
    pub name: String,
}

impl From<ClientKind> for AttachClient {
    fn from(kind: ClientKind) -> Self {
        Self {
            kind,
            instance: None,
            pid: None,
            name: String::new(),
        }
    }
}

/// What a bus tells the engine when a client joins or leaves a session: the
/// engine tells the daemon's scripts. Called with no bus lock held.
pub trait RosterListener: Send + Sync {
    /// A client attached (announced by [`SessionBus::announce_attached`]).
    fn attached(&self, session_id: &str, client: &ClientInfo);
    /// An announced client detached.
    fn detached(&self, session_id: &str, client: &ClientInfo);
}

/// What the bus knows of an attached client, or of a hold kept for one.
#[derive(Clone, Debug)]
struct ClientEntry {
    kind: ClientKind,
    name: String,
    pid: Option<i32>,
    instance: Option<String>,
    attached_at: u64,
    focus: Option<String>,
    /// The clients of the session were told of it. A writer the engine only
    /// tried (a subscribe that found nothing to replay) never is, and so is
    /// never told gone.
    announced: bool,
}

impl ClientEntry {
    fn info(&self, id: u64, owns_input: bool, hold: Hold) -> ClientInfo {
        ClientInfo {
            id,
            kind: self.kind,
            name: self.name.clone(),
            pid: self.pid,
            instance: self.instance.clone(),
            attached_at: self.attached_at,
            owns_input,
            focus: self.focus.clone(),
            return_hold: hold == Hold::Return,
            owner_hold: hold == Hold::Owner,
        }
    }
}

/// What a roster entry without a writer of its own is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// An attached client.
    No,
    /// Kept for a client that went away and is coming back.
    Return,
    /// Kept for a connection that closes the session when it ends.
    Owner,
}

/// Who owns a session's input, and who is promised it.
#[derive(Debug, Default)]
struct InputOwner {
    /// The owning client's id.
    client: Option<u64>,
    /// The instance the owner said it was, kept to hand across a handoff.
    instance: Option<String>,
    /// The instance the next owner must be, until the deadline. A daemon
    /// that took over a handoff sets it, so the client that owned the input
    /// before is not beaten to it by one that happens to reconnect first.
    reservation: Option<(String, Instant)>,
}

/// The mailbox a session's bus delivers its stream to: one daemon
/// connection's channel, bounded by what the connection's writer has not
/// yet written to the socket.
///
/// A bus fan-out cannot await a slow client, so the bound has to refuse:
/// once the writer's bound is reached ([`Writer::bounded`],
/// [`Writer::bounded_by_memory`]), [`Writer::send`] refuses, the writer reads
/// as closed and the bus prunes it. Nothing is
/// dropped on the quiet — the daemon cuts the whole connection, the client
/// sees the socket close, and it replays what it missed after reconnecting.
/// The connection's writer task lowers the count as it drains, through the
/// meter [`Writer::bounded`] hands it.
#[derive(Clone)]
pub struct Writer {
    tx: Tx,
    state: Arc<WriterState>,
}

/// A message on its way to writers, with the line it is on the wire made at
/// most once. One frame goes to every writer of an event, so the size check
/// of each bounded writer, its meter and the socket write share one
/// serialization.
pub struct Frame {
    message: Arc<ServerMessage>,
    line: OnceLock<Result<Vec<u8>, String>>,
}

impl Frame {
    pub fn new(message: impl Into<Arc<ServerMessage>>) -> Arc<Self> {
        Arc::new(Self {
            message: message.into(),
            line: OnceLock::new(),
        })
    }

    pub fn message(&self) -> &Arc<ServerMessage> {
        &self.message
    }

    /// The NDJSON line, newline included, or why the message has none: it is
    /// past [`rb_ipc::MAX_FRAME_BYTES`] or does not serialize.
    pub fn line(&self) -> Result<&[u8], &str> {
        self.line
            .get_or_init(|| {
                rb_ipc::encode_frame(self.message.as_ref(), rb_ipc::MAX_FRAME_BYTES)
                    .map_err(|e| e.to_string())
            })
            .as_deref()
            .map_err(String::as_str)
    }

    /// Serialized size without the newline, what the byte bound counts.
    fn size(&self) -> Option<usize> {
        self.line().ok().map(|line| line.len() - 1)
    }
}

/// Where a writer's messages go: a socket's writer task takes frames, an
/// in-memory client takes the messages.
#[derive(Clone)]
enum Tx {
    Messages(UnboundedSender<Arc<ServerMessage>>),
    Frames(UnboundedSender<Arc<Frame>>),
}

impl Tx {
    fn send(&self, frame: &Arc<Frame>) -> bool {
        match self {
            Tx::Messages(tx) => tx.send(frame.message.clone()).is_ok(),
            Tx::Frames(tx) => tx.send(frame.clone()).is_ok(),
        }
    }

    fn is_closed(&self) -> bool {
        match self {
            Tx::Messages(tx) => tx.is_closed(),
            Tx::Frames(tx) => tx.is_closed(),
        }
    }

    async fn closed(&self) {
        match self {
            Tx::Messages(tx) => tx.closed().await,
            Tx::Frames(tx) => tx.closed().await,
        }
    }
}

struct WriterState {
    /// Messages queued for the socket but not written yet.
    queued: AtomicUsize,
    /// The lines of every queued message, at most twice
    /// [`rb_ipc::MAX_FRAME_BYTES`].
    bytes: AtomicUsize,
    /// What the queued small frames hold ([`small_frame_cost`]).
    small: AtomicUsize,
    /// Set when the bound refused a message: the connection is being cut.
    cut: AtomicBool,
    cancel: tokio_util::sync::CancellationToken,
    /// `None` for a writer with no bound, which makes no lines.
    bound: Option<Bound>,
}

/// The lines a writer may hold queued: two of the largest, so one can wait
/// while another is written.
const LINE_BYTES_BOUND: usize = 2 * rb_ipc::MAX_FRAME_BYTES;

#[derive(Clone, Copy)]
struct Bound {
    /// The most messages queued.
    messages: usize,
    /// The most [`WriterState::small`] may reach.
    small: usize,
    /// The most [`WriterState::bytes`] may reach.
    bytes: usize,
}

impl WriterState {
    fn new(bound: Option<Bound>) -> Arc<Self> {
        Arc::new(Self {
            queued: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            small: AtomicUsize::new(0),
            cut: AtomicBool::new(false),
            cancel: tokio_util::sync::CancellationToken::new(),
            bound,
        })
    }

    /// Reserve room for a frame of `size` line bytes, or say there is none.
    fn reserve(&self, bound: Bound, size: usize) -> bool {
        let add = |counter: &AtomicUsize, amount: usize, max: usize| {
            counter
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    n.checked_add(amount).filter(|n| *n <= max)
                })
                .is_ok()
        };
        if !add(&self.queued, 1, bound.messages) {
            return false;
        }
        if !add(&self.bytes, size, bound.bytes) {
            self.queued.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        if !add(&self.small, small_frame_cost(size), bound.small) {
            self.bytes.fetch_sub(size, Ordering::Relaxed);
            self.queued.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Give back what a frame of `size` line bytes reserved.
    fn release(&self, size: usize) {
        self.small
            .fetch_sub(small_frame_cost(size), Ordering::Relaxed);
        self.bytes.fetch_sub(size, Ordering::Relaxed);
        self.queued.fetch_sub(1, Ordering::Relaxed);
    }

    fn refuse(&self) {
        self.cut.store(true, Ordering::Relaxed);
        self.cancel.cancel();
    }
}

impl Writer {
    /// A writer with no bound, for in-memory links and tests.
    pub fn unbounded(tx: UnboundedSender<Arc<ServerMessage>>) -> Self {
        Self {
            tx: Tx::Messages(tx),
            state: WriterState::new(None),
        }
    }

    /// A writer that holds at most `limit` unwritten messages, with the
    /// meter its writer task reports written frames on.
    pub fn bounded(tx: UnboundedSender<Arc<Frame>>, limit: usize) -> (Self, WriterMeter) {
        Self::with_bound(
            tx,
            Bound {
                messages: limit,
                small: usize::MAX,
                bytes: LINE_BYTES_BOUND,
            },
        )
    }

    /// A writer bounded by what its queue holds in memory: small frames (a
    /// streamed delta, a status) up to `small` bytes, each what
    /// [`small_frame_cost`] charges, and large ones up to twice
    /// [`rb_ipc::MAX_FRAME_BYTES`] of lines, so one of the largest can wait
    /// while another is written.
    pub fn bounded_by_memory(tx: UnboundedSender<Arc<Frame>>, small: usize) -> (Self, WriterMeter) {
        Self::with_bound(
            tx,
            Bound {
                messages: usize::MAX,
                small,
                bytes: LINE_BYTES_BOUND,
            },
        )
    }

    fn with_bound(tx: UnboundedSender<Arc<Frame>>, bound: Bound) -> (Self, WriterMeter) {
        let state = WriterState::new(Some(bound));
        (
            Self {
                tx: Tx::Frames(tx),
                state: state.clone(),
            },
            WriterMeter { state },
        )
    }

    /// A bounded in-memory relay. Receiving a message releases its count and
    /// serialized-byte reservation; overflow closes only this relay.
    pub fn channel(limit: usize) -> (Self, WriterReceiver) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (writer, meter) = Self::bounded(tx, limit);
        (writer, WriterReceiver { rx, meter })
    }

    /// Queue `message`. `false` means the message was not queued: the writer
    /// is gone, or past its bound.
    pub fn send(&self, message: Arc<ServerMessage>) -> bool {
        self.send_frame(&Frame::new(message))
    }

    /// [`Writer::send`] for a frame that may go to other writers too.
    pub fn send_frame(&self, frame: &Arc<Frame>) -> bool {
        if self.is_closed() {
            return false;
        }
        let Some(bound) = self.state.bound else {
            return self.tx.send(frame);
        };
        let Some(size) = frame.size() else {
            self.state.refuse();
            return false;
        };
        if !self.state.reserve(bound, size) {
            self.state.refuse();
            return false;
        }
        if !self.tx.send(frame) {
            self.state.release(size);
            return false;
        }
        true
    }

    /// Whether the bound refused a message: the client stopped reading,
    /// and its connection is being cut.
    pub fn overflowed(&self) -> bool {
        self.state.cut.load(Ordering::Relaxed)
    }

    /// Cancellation shared with the socket reader and writer on overflow.
    pub fn cancellation(&self) -> tokio_util::sync::CancellationToken {
        self.state.cancel.clone()
    }

    /// Wait until the receiver is gone or overflow cuts this connection.
    pub async fn closed(&self) {
        tokio::select! {
            _ = self.tx.closed() => {},
            _ = self.state.cancel.cancelled() => {},
        }
    }

    /// Whether the writer's messages go out as lines, which name a stream
    /// by its header: a socket's writer, not an in-memory client.
    fn writes_lines(&self) -> bool {
        matches!(self.tx, Tx::Frames(_))
    }

    /// Whether this writer can take another message.
    pub fn is_closed(&self) -> bool {
        self.state.cancel.is_cancelled()
            || self.state.cut.load(Ordering::Relaxed)
            || self.tx.is_closed()
    }
}

impl From<UnboundedSender<Arc<ServerMessage>>> for Writer {
    fn from(tx: UnboundedSender<Arc<ServerMessage>>) -> Self {
        Self::unbounded(tx)
    }
}

/// The writer task's side of a bounded [`Writer`]: how many messages are
/// still queued, and whether producers have given up on this connection.
pub struct WriterMeter {
    state: Arc<WriterState>,
}

impl WriterMeter {
    /// One queued frame reached the socket.
    pub fn written(&self, frame: &Frame) {
        self.state
            .release(frame.size().expect("admitted frame size"));
    }

    /// Producers refused this connection: past its bound, or cut.
    pub fn cut(&self) -> bool {
        self.state.cut.load(Ordering::Relaxed)
    }

    /// Messages queued but not written.
    pub fn queued(&self) -> usize {
        self.state.queued.load(Ordering::Relaxed)
    }
}

/// The receiving side of a bounded in-memory [`Writer`] relay.
pub struct WriterReceiver {
    rx: UnboundedReceiver<Arc<Frame>>,
    meter: WriterMeter,
}

impl WriterReceiver {
    /// Receive the next message, or stop immediately when producers overflowed.
    pub async fn recv(&mut self) -> Option<Arc<ServerMessage>> {
        let frame = tokio::select! {
            biased;
            _ = self.meter.state.cancel.cancelled() => return None,
            frame = self.rx.recv() => frame,
        }?;
        self.meter.written(&frame);
        Some(frame.message.clone())
    }

    /// Whether senders are gone or this relay overflowed.
    pub fn is_closed(&self) -> bool {
        self.meter.cut() || self.rx.is_closed()
    }
}

/// What one lock guards, so an event's `seq`, its place among the kept
/// events and its delivery to every writer happen in one order.
#[derive(Default)]
struct Stream {
    /// Each writer, with whether a person may be at its client.
    writers: Vec<(u64, Writer, bool)>,
    mapper: EventMapper,
    /// Events sent in this epoch. The low half of `seq`.
    sent: u32,
    /// The turn of the last event sent: the next one leaves its `turn_id` out
    /// on the socket when it is the same.
    last_turn: Option<String>,
    kept: VecDeque<(u64, Arc<ServerMessage>)>,
    /// The session's status. A change to it goes out as a `Status` event
    /// right after the event that caused it.
    status: StatusTracker,
    /// Child-only presentation history. Independent of the turn-held record.
    projection: Vec<ServerEvent>,
    // Independent of the assistant stream, whose deltas collapse on finish.
    observed_queue: Vec<rb_ipc::QueuedInput>,
    observers: Vec<(u64, Writer)>,
    observation_closed: bool,
    /// What holds the session open: every client attached and not yet
    /// detached, and every hold a connection took (`hold`). A writer pruned
    /// because its connection died still holds until the connection's
    /// teardown detaches it, so the session ends once, when the last one
    /// lets go.
    holders: std::collections::HashSet<u64>,
    /// The process of each attached client, when known.
    holder_pids: std::collections::HashMap<u64, i32>,
    /// The holds among them kept for a client that lost its link and is
    /// coming back (`hold_for_return`), with its process when known. Only an
    /// attach of that process takes one over
    /// ([`SessionBus::take_return_holds`]).
    return_holds: std::collections::HashMap<u64, Option<i32>>,
    /// What is known of each attached client and each return hold.
    clients: HashMap<u64, ClientEntry>,
    /// The holds of connections that close the session when they end, with
    /// the connection each is told through.
    owner_holds: HashMap<u64, Writer>,
}

pub struct SessionBus {
    session_id: String,
    /// For a child agent's session: the parent's tool call it runs under,
    /// stamped on every event of its stream.
    parent_tool_use_id: Option<String>,
    /// What the stream's events go by on the socket (`StreamHeader`).
    sid: u32,
    epoch: u32,
    child: bool,
    stream: Mutex<Stream>,
    input_owner: Mutex<InputOwner>,
    listener: OnceLock<Arc<dyn RosterListener>>,
}

impl SessionBus {
    /// The bus of a session whose stream starts now. A session record
    /// counts the times its stream started in `event_epoch`.
    pub fn new(session_id: &str) -> Self {
        Self::with_epoch(session_id, 0)
    }

    /// The bus of a session whose stream started `epoch` times before. Its
    /// events number from `epoch << 32`, above any earlier daemon's.
    pub fn with_epoch(session_id: &str, epoch: u32) -> Self {
        Self {
            session_id: session_id.to_string(),
            parent_tool_use_id: None,
            sid: NEXT_SID.fetch_add(1, Ordering::Relaxed),
            epoch,
            child: false,
            stream: Mutex::new(Stream::default()),
            input_owner: Mutex::new(InputOwner::default()),
            listener: OnceLock::new(),
        }
    }

    /// Tell `listener` when an announced client joins or leaves. Set once;
    /// a second call changes nothing.
    pub fn set_listener(&self, listener: Arc<dyn RosterListener>) {
        let _ = self.listener.set(listener);
    }

    /// The bus of a child agent's session, which runs under the parent's
    /// tool call `parent_tool_use_id`.
    pub fn for_child(session_id: &str, parent_tool_use_id: Option<String>) -> Self {
        Self {
            parent_tool_use_id,
            child: true,
            ..Self::new(session_id)
        }
    }

    fn seq(&self, sent: u32) -> u64 {
        (u64::from(self.epoch) << 32) | u64::from(sent)
    }

    fn stream(&self) -> std::sync::MutexGuard<'_, Stream> {
        self.stream.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The `seq` of the last stream event, or of none (the epoch's base)
    /// when nothing was sent yet.
    pub fn last_seq(&self) -> u64 {
        self.seq(self.stream().sent)
    }

    /// Register a writer. The first attacher claims input ownership;
    /// subsequent attachers are read-only until the owner detaches. While
    /// the bus holds a reservation (see [`SessionBus::reserve_owner`]) the
    /// first attacher is the owner only if it is the reserved instance.
    pub fn attach(&self, sender: impl Into<Writer>) -> AttachHandle {
        self.attach_after(sender, None).0
    }

    /// [`SessionBus::attach`] for a client of `kind`, which decides whether it
    /// counts in [`SessionBus::interactive_clients`].
    pub fn attach_as(
        &self,
        sender: impl Into<Writer>,
        client: impl Into<AttachClient>,
    ) -> AttachHandle {
        self.attach_after_as(sender, None, client).0
    }

    /// Register a writer that saw the stream up to `from_seq`. When the bus
    /// still keeps every event after it, they go to the writer first and the
    /// second value is true. Otherwise the writer gets only what comes next.
    pub fn attach_after(
        &self,
        sender: impl Into<Writer>,
        from_seq: Option<u64>,
    ) -> (AttachHandle, bool) {
        self.attach_after_as(sender, from_seq, ClientKind::default())
    }

    /// [`SessionBus::attach_after`] for `client`.
    pub fn attach_after_as(
        &self,
        sender: impl Into<Writer>,
        from_seq: Option<u64>,
        client: impl Into<AttachClient>,
    ) -> (AttachHandle, bool) {
        let sender = sender.into();
        let AttachClient {
            kind,
            instance,
            pid,
            name,
        } = client.into();
        let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        let replayed = {
            let mut stream = self.stream();
            let replay = from_seq.and_then(|from| self.kept_after(&stream, from));
            let replayed = replay.is_some();
            let replay = replay.unwrap_or_default();
            if sender.writes_lines() {
                let _ = sender.send(Arc::new(ServerMessage::Stream(
                    self.header(&stream, replay.first()),
                )));
            }
            for message in replay {
                let _ = sender.send(message);
            }
            stream
                .writers
                .push((client_id, sender, kind.is_interactive()));
            stream.holders.insert(client_id);
            if let Some(pid) = pid {
                stream.holder_pids.insert(client_id, pid);
            }
            stream.clients.insert(
                client_id,
                ClientEntry {
                    kind,
                    name,
                    pid,
                    instance: instance.clone(),
                    attached_at: unix_ms_now() / 1000,
                    focus: None,
                    announced: false,
                },
            );
            replayed
        };
        let is_input_owner = {
            let mut owner = self.input_owner.lock().unwrap_or_else(|e| e.into_inner());
            if owner.client.is_some() {
                false
            } else {
                // The deadline is checked here, not by a timer: nothing
                // else reads a reservation.
                if owner
                    .reservation
                    .as_ref()
                    .is_some_and(|(_, until)| *until <= Instant::now())
                {
                    owner.reservation = None;
                }
                let kept_for_another = owner
                    .reservation
                    .as_ref()
                    .is_some_and(|(reserved, _)| instance.as_ref() != Some(reserved));
                if kept_for_another {
                    // The reservation stays for the client it names.
                    false
                } else {
                    owner.reservation = None;
                    owner.client = Some(client_id);
                    owner.instance = instance;
                    true
                }
            }
        };
        (
            AttachHandle {
                client_id,
                is_input_owner,
                payload_mark: 0,
            },
            replayed,
        )
    }

    /// The header a writer gets before `first`, the first event it is sent,
    /// or before the next event of the stream.
    fn header(&self, stream: &Stream, first: Option<&Arc<ServerMessage>>) -> StreamHeader {
        let turn_id = match first.map(|message| message.as_ref()) {
            Some(ServerMessage::Event(event)) if event.wire.same_turn => event.turn_id.clone(),
            Some(_) => None,
            None => stream.last_turn.clone(),
        };
        StreamHeader {
            sid: self.sid,
            v: rb_ipc::EVENT_VERSION,
            session_id: self.session_id.clone(),
            parent_tool_use_id: self.parent_tool_use_id.clone(),
            turn_id,
        }
    }

    /// Every kept event after `from`, or `None` when some of them are gone
    /// or `from` is not a `seq` of this stream.
    fn kept_after(&self, stream: &Stream, from: u64) -> Option<Vec<Arc<ServerMessage>>> {
        let last = self.seq(stream.sent);
        if from >> 32 != u64::from(self.epoch) || from > last {
            return None;
        }
        if from == last {
            return Some(Vec::new());
        }
        let oldest = stream.kept.front()?.0;
        if oldest > from + 1 {
            return None;
        }
        Some(
            stream
                .kept
                .iter()
                .filter(|(seq, _)| *seq > from)
                .map(|(_, message)| message.clone())
                .collect(),
        )
    }

    /// Drop a writer, or a hold. If the writer was the input owner,
    /// ownership is released so the next attacher can claim it. True when
    /// this took the last holder away: nothing holds the session now, and it
    /// had something holding it until this call.
    pub fn detach(&self, client_id: u64) -> bool {
        self.detach_inner(client_id, false)
    }

    /// [`SessionBus::detach`] for a client that leaves the session. When it
    /// owned the input and another interactive client is attached, the input
    /// goes to the one attached the longest, unless the bus holds a
    /// reservation of the input for a client that is coming back. Otherwise
    /// a call waiting on an answer would wait for ever. The session's
    /// clients are told who owns the input now.
    pub fn leave(&self, client_id: u64) -> bool {
        self.detach_inner(client_id, true)
    }

    fn detach_inner(&self, client_id: u64, hand_over: bool) -> bool {
        let (last, left) = {
            let mut stream = self.stream();
            // Read before the ownership is let go of: the record says
            // whether the client owned the input when it left.
            let owned = self.input_owner() == Some(client_id);
            stream.writers.retain(|(id, _, _)| *id != client_id);
            let hold = if stream.return_holds.remove(&client_id).is_some() {
                Hold::Return
            } else if stream.owner_holds.remove(&client_id).is_some() {
                Hold::Owner
            } else {
                Hold::No
            };
            stream.holder_pids.remove(&client_id);
            let last = stream.holders.remove(&client_id) && stream.holders.is_empty();
            let gone = stream.clients.remove(&client_id);
            let instance = gone.as_ref().and_then(|entry| entry.instance.clone());
            let left = gone
                .filter(|entry| entry.announced)
                .map(|entry| (entry.info(client_id, owned, hold), hold));
            if let Some((info, _)) = &left {
                Self::tell_clients(
                    &mut stream,
                    None,
                    ServerEvent::ClientDetached {
                        session_id: self.session_id.clone(),
                        client_id: info.id,
                    },
                );
            }
            if owned {
                {
                    let mut owner = self.input_owner.lock().unwrap_or_else(|e| e.into_inner());
                    owner.client = None;
                    owner.instance = None;
                }
                if hand_over {
                    self.hand_input_over(&mut stream);
                }
            } else if hand_over && hold == Hold::Return {
                // A hold kept for a client that is coming back ends because
                // its process is gone: the input kept for its instance is
                // kept for no one, and goes to a client that is here.
                {
                    let mut owner = self.input_owner.lock().unwrap_or_else(|e| e.into_inner());
                    if owner
                        .reservation
                        .as_ref()
                        .is_some_and(|(reserved, _)| Some(reserved) == instance.as_ref())
                    {
                        owner.reservation = None;
                    }
                }
                self.hand_input_over(&mut stream);
            }
            (last, left)
        };
        // A hold stands in for a client that is gone already: its end is
        // no client leaving.
        if let Some((info, Hold::No)) = left
            && let Some(listener) = self.listener.get()
        {
            listener.detached(&self.session_id, &info);
        }
        last
    }

    /// Give the input, which nobody owns, to the interactive client attached
    /// the longest, and tell the session's clients. Nothing when the input is
    /// promised to a client that is coming back, or no interactive client is
    /// attached.
    fn hand_input_over(&self, stream: &mut Stream) {
        let mut owner = self.input_owner.lock().unwrap_or_else(|e| e.into_inner());
        if owner.client.is_some() {
            return;
        }
        let now = Instant::now();
        if owner
            .reservation
            .as_ref()
            .is_some_and(|(_, until)| *until > now)
        {
            return;
        }
        let Some(next) = stream
            .writers
            .iter()
            .filter(|(id, writer, interactive)| {
                *interactive
                    && !writer.is_closed()
                    && stream.clients.get(id).is_some_and(|entry| entry.announced)
            })
            .map(|(id, _, _)| *id)
            .min()
        else {
            return;
        };
        owner.client = Some(next);
        owner.instance = stream.clients.get(&next).and_then(|e| e.instance.clone());
        owner.reservation = None;
        drop(owner);
        Self::tell_clients(
            stream,
            None,
            ServerEvent::InputOwnerChanged {
                session_id: self.session_id.clone(),
                client_id: next,
            },
        );
        let notice = Frame::new(ServerMessage::Push {
            event: ServerEvent::Info {
                message: "You now own this session's input: the client that did has left."
                    .to_string(),
            },
        });
        if let Some((_, writer, _)) = stream.writers.iter().find(|(id, _, _)| *id == next) {
            writer.send_frame(&notice);
        }
    }

    /// Tell the clients of the session that `client_id` attached, and the
    /// listener. Not the client itself: it starts from the list the attach
    /// answers with. A writer that is not announced is not a client yet.
    pub fn announce_attached(&self, client_id: u64) {
        let info = {
            let mut stream = self.stream();
            let owned = self.input_owner() == Some(client_id);
            let Some(entry) = stream.clients.get_mut(&client_id) else {
                return;
            };
            if entry.announced {
                return;
            }
            entry.announced = true;
            let info = entry.info(client_id, owned, Hold::No);
            Self::tell_clients(
                &mut stream,
                Some(client_id),
                ServerEvent::ClientAttached {
                    session_id: self.session_id.clone(),
                    client: info.clone(),
                },
            );
            info
        };
        if let Some(listener) = self.listener.get() {
            listener.attached(&self.session_id, &info);
        }
    }

    /// Send `event` as a push to every writer but `except`.
    fn tell_clients(stream: &mut Stream, except: Option<u64>, event: ServerEvent) {
        let frame = Frame::new(ServerMessage::Push { event });
        stream
            .writers
            .retain(|(id, writer, _)| Some(*id) == except || writer.send_frame(&frame));
    }

    /// Send `event` as a push to client `client_id` alone. False when it is
    /// no writer of the bus.
    pub fn send_to(&self, client_id: u64, event: ServerEvent) -> bool {
        let stream = self.stream();
        let frame = Frame::new(ServerMessage::Push { event });
        stream
            .writers
            .iter()
            .find(|(id, _, _)| *id == client_id)
            .map(|(_, writer, _)| writer)
            .or_else(|| stream.owner_holds.get(&client_id))
            .is_some_and(|writer| writer.send_frame(&frame))
    }

    /// Hold the session open for a connection that asked to close it when it
    /// ends, as [`SessionBus::hold`] does, and list the connection as a
    /// client (`client`, whose connection is `writer`). It can be told it
    /// was detached through [`SessionBus::send_to`], and a detach of the
    /// hold lets go of it.
    pub fn hold_for_owner(&self, client: impl Into<AttachClient>, writer: Writer) -> u64 {
        let AttachClient {
            kind,
            instance,
            pid,
            name,
        } = client.into();
        let id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.stream();
        stream.holders.insert(id);
        stream.owner_holds.insert(id, writer);
        let entry = ClientEntry {
            kind,
            name,
            pid,
            instance,
            attached_at: unix_ms_now() / 1000,
            focus: None,
            announced: true,
        };
        let info = entry.info(id, false, Hold::Owner);
        stream.clients.insert(id, entry);
        Self::tell_clients(
            &mut stream,
            None,
            ServerEvent::ClientAttached {
                session_id: self.session_id.clone(),
                client: info,
            },
        );
        id
    }

    /// Whether `client_id` holds the session: an attached client or a hold.
    pub fn has_client(&self, client_id: u64) -> bool {
        self.stream().holders.contains(&client_id)
    }

    /// The announced clients of the session, and the holds kept for clients
    /// coming back, in the order they joined.
    pub fn client_infos(&self) -> Vec<ClientInfo> {
        let stream = self.stream();
        self.roster(&stream)
    }

    fn hold_of(stream: &Stream, id: u64) -> Hold {
        if stream.return_holds.contains_key(&id) {
            Hold::Return
        } else if stream.owner_holds.contains_key(&id) {
            Hold::Owner
        } else {
            Hold::No
        }
    }

    fn roster(&self, stream: &Stream) -> Vec<ClientInfo> {
        let owner = self.input_owner();
        let mut infos: Vec<ClientInfo> = stream
            .clients
            .iter()
            .filter(|(_, entry)| entry.announced)
            .map(|(id, entry)| entry.info(*id, owner == Some(*id), Self::hold_of(stream, *id)))
            .collect();
        infos.sort_by_key(|info| info.id);
        infos
    }

    /// Run `f` on the roster of clients with the bus's lock held. A change
    /// to the roster is told to the clients under the same lock, so what `f`
    /// queues for a client (the list an attach answers with) comes after
    /// every change it holds and before every change it does not: the
    /// client's copy never goes back in time. `f` must not call the bus.
    pub fn with_roster<R>(&self, f: impl FnOnce(Vec<ClientInfo>) -> R) -> R {
        let stream = self.stream();
        f(self.roster(&stream))
    }

    /// The record of one announced client or hold.
    pub fn client_info(&self, client_id: u64) -> Option<ClientInfo> {
        let stream = self.stream();
        let owner = self.input_owner();
        stream
            .clients
            .get(&client_id)
            .filter(|entry| entry.announced)
            .map(|entry| {
                entry.info(
                    client_id,
                    owner == Some(client_id),
                    Self::hold_of(&stream, client_id),
                )
            })
    }

    /// Say which child session `client_id` views, or none for the session
    /// itself. The session's clients hear a change.
    pub fn set_focus(&self, client_id: u64, focus: Option<String>) {
        self.change_focus(client_id, |_| true, focus);
    }

    /// Take `client_id` back to the session, when it still views `child`: a
    /// view that ended after another one opened leaves the new one alone.
    pub fn clear_focus_of(&self, client_id: u64, child: &str) {
        self.change_focus(client_id, |now| now == Some(child), None);
    }

    fn change_focus(
        &self,
        client_id: u64,
        when: impl FnOnce(Option<&str>) -> bool,
        focus: Option<String>,
    ) {
        let mut stream = self.stream();
        let Some(entry) = stream.clients.get_mut(&client_id) else {
            return;
        };
        if !entry.announced || entry.focus == focus || !when(entry.focus.as_deref()) {
            return;
        }
        entry.focus.clone_from(&focus);
        Self::tell_clients(
            &mut stream,
            None,
            ServerEvent::ClientFocused {
                session_id: self.session_id.clone(),
                client_id,
                focus,
            },
        );
    }

    /// Hold the session open without a writer: a connection that asked to
    /// close it when it ends holds it until then. [`SessionBus::detach`]
    /// with the id lets go.
    pub fn hold(&self) -> u64 {
        let id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        self.stream().holders.insert(id);
        id
    }

    /// Hold the session open for a client of process `pid` that lost its
    /// link and is coming back. An attach of the same process takes it over
    /// ([`SessionBus::take_return_holds`]), and [`SessionBus::detach`] with
    /// the id lets go of it before then.
    ///
    /// `of` is the client that left: the hold is listed as it was, so a
    /// client that lists the session's clients still sees who it waits for.
    pub fn hold_for_return(&self, pid: Option<i32>, of: Option<u64>) -> u64 {
        let id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.stream();
        stream.holders.insert(id);
        stream.return_holds.insert(id, pid);
        let kept = of
            .and_then(|of| stream.clients.get(&of))
            .filter(|entry| entry.announced)
            .cloned();
        if let Some(entry) = kept {
            let entry = ClientEntry {
                pid: pid.or(entry.pid),
                focus: None,
                ..entry
            };
            let info = entry.info(id, false, Hold::Return);
            stream.clients.insert(id, entry);
            Self::tell_clients(
                &mut stream,
                None,
                ServerEvent::ClientAttached {
                    session_id: self.session_id.clone(),
                    client: info,
                },
            );
        }
        id
    }

    /// The client of process `pid` came back: the holds kept for it go, and
    /// its attachment holds the session in their place. Holds kept for other
    /// processes, or for none known, stay.
    pub fn take_return_holds(&self, pid: i32) {
        let mut stream = self.stream();
        let taken: Vec<u64> = stream
            .return_holds
            .iter()
            .filter(|(_, owner)| **owner == Some(pid))
            .map(|(hold, _)| *hold)
            .collect();
        for hold in taken {
            stream.return_holds.remove(&hold);
            stream.holders.remove(&hold);
            if stream
                .clients
                .remove(&hold)
                .is_some_and(|entry| entry.announced)
            {
                Self::tell_clients(
                    &mut stream,
                    None,
                    ServerEvent::ClientDetached {
                        session_id: self.session_id.clone(),
                        client_id: hold,
                    },
                );
            }
        }
    }

    /// How many clients and holds keep the session open.
    pub fn holder_count(&self) -> u32 {
        u32::try_from(self.stream().holders.len()).unwrap_or(u32::MAX)
    }

    /// How many hold it besides the clients that are coming back: the
    /// clients another one must not take the session from.
    pub fn client_count(&self) -> u32 {
        let stream = self.stream();
        u32::try_from(stream.holders.len() - stream.return_holds.len()).unwrap_or(u32::MAX)
    }

    /// [`SessionBus::client_count`] without the clients of process `pid`:
    /// the other programs that hold the session.
    pub fn clients_besides(&self, pid: Option<i32>) -> u32 {
        let stream = self.stream();
        let count = stream
            .holders
            .iter()
            .filter(|id| !stream.return_holds.contains_key(id))
            .filter(|id| pid.is_none() || stream.holder_pids.get(id).copied() != pid)
            .count();
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    /// Whether this is a child agent's bus. A child lives and dies with its
    /// parent, never with the clients on its own bus.
    pub fn is_child(&self) -> bool {
        self.child
    }

    /// Keep the input for the client whose `Hello` said `instance`, until
    /// `until`. While the session has no owner, a client of another
    /// instance attaches read-only and the reserved one becomes the owner,
    /// whatever the order they attach in. A daemon that took over a handoff
    /// sets it for the client that owned the input before.
    pub fn reserve_owner(&self, instance: String, until: Instant) {
        self.input_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reservation = Some((instance, until));
    }

    /// The instance the current owner said it was, if it said one.
    pub fn owner_instance(&self) -> Option<String> {
        self.input_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .instance
            .clone()
    }

    /// Serialize an observer delivery with owner revocation.
    pub fn if_input_owner(&self, client_id: u64, deliver: impl FnOnce()) -> bool {
        let owner = self.input_owner.lock().unwrap_or_else(|e| e.into_inner());
        if owner.client != Some(client_id) {
            return false;
        }
        deliver();
        true
    }

    pub fn is_input_owner(&self, client_id: u64) -> bool {
        self.input_owner
            .lock()
            .map(|o| o.client == Some(client_id))
            .unwrap_or(false)
    }

    /// The client that owns the input, if one does.
    pub fn input_owner(&self) -> Option<u64> {
        self.input_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .client
    }

    /// Some client owns the input.
    pub fn has_input_owner(&self) -> bool {
        self.input_owner
            .lock()
            .map(|o| o.client.is_some())
            .unwrap_or(false)
    }

    /// Broadcast an event to every attached writer. Closed writers are
    /// silently dropped — this happens when a client disconnects without
    /// calling detach explicitly (e.g. socket EOF).
    ///
    /// The message is wrapped in an `Arc` once here and a clone of that
    /// `Arc` is sent to each subscriber, so a 1MB transcript snapshot
    /// (e.g. a tool result) is not deep-cloned per attached client.
    pub fn send(&self, event: ServerEvent) {
        self.send_in(event, None);
    }

    /// [`SessionBus::send`] for an event of the turn `turn_id`.
    pub fn send_in_turn(&self, event: ServerEvent, turn_id: &str) {
        self.send_in(event, Some(turn_id));
    }

    fn send_in(&self, event: ServerEvent, turn_id: Option<&str>) {
        let mut stream = self.stream();
        if self.child && Self::observable(&event) {
            match &event {
                ServerEvent::InputQueue { items, .. } => stream.observed_queue.clone_from(items),
                ServerEvent::InputDelivered { client_msg_id, .. } => {
                    stream
                        .observed_queue
                        .retain(|item| &item.client_msg_id != client_msg_id);
                }
                _ => Self::project(&mut stream.projection, event.clone()),
            }
            let frame = Frame::new(ServerMessage::Push {
                event: event.clone(),
            });
            stream
                .observers
                .retain(|(_, writer)| writer.send_frame(&frame));
        }
        stream.status.observe(&event);
        match stream.mapper.map(&self.session_id, event) {
            Mapped::Folded => return,
            Mapped::Push(event) => {
                Self::deliver(&mut stream, &Frame::new(ServerMessage::Push { event }));
            }
            Mapped::Event(event) => self.emit(&mut stream, event, turn_id),
        }
        self.send_status_change(&mut stream, turn_id);
    }

    /// Number `event`, keep it for a client that resumes, and send it to
    /// every writer.
    fn emit(&self, stream: &mut Stream, event: Event, turn_id: Option<&str>) {
        stream.sent += 1;
        let seq = self.seq(stream.sent);
        let same_turn = stream.last_turn.as_deref() == turn_id;
        if !same_turn {
            stream.last_turn = turn_id.map(str::to_string);
        }
        let message = Arc::new(ServerMessage::Event(SessionEvent {
            v: rb_ipc::EVENT_VERSION,
            seq,
            ts: (!event.is_delta()).then(unix_ms_now),
            session_id: self.session_id.clone(),
            turn_id: turn_id.map(str::to_string),
            parent_tool_use_id: self.parent_tool_use_id.clone(),
            event,
            wire: Wire {
                sid: self.sid,
                same_turn,
            },
        }));
        if stream.kept.len() == KEPT_EVENTS {
            stream.kept.pop_front();
        }
        stream.kept.push_back((seq, message.clone()));
        Self::deliver(stream, &Frame::new(message));
    }

    /// The kept ring holds the message alone: its line lives only while a
    /// writer still has the frame queued.
    fn deliver(stream: &mut Stream, frame: &Arc<Frame>) {
        stream.writers.retain(|(_, w, _)| w.send_frame(frame));
    }

    /// Send the status when it differs from the one the clients have.
    fn send_status_change(&self, stream: &mut Stream, turn_id: Option<&str>) {
        if let Some(status) = stream.status.take_change() {
            self.emit(stream, Event::Status { status }, turn_id);
        }
    }

    /// Give the session's status the settings it opened with. Nothing is sent:
    /// the reply to the open carries it. Does nothing when the bus has a
    /// status already.
    pub fn seed_status(&self, status: StatusSnapshot) {
        self.stream().status.seed(status);
    }

    /// Change what the status holds beyond what events tell it, such as the
    /// model or the permission mode. A change goes out as a `Status` event.
    pub fn update_status(&self, change: impl FnOnce(&mut StatusTracker)) {
        let mut stream = self.stream();
        change(&mut stream.status);
        self.send_status_change(&mut stream, None);
    }

    /// The session's status as it stands. `None` before the session opened
    /// on this bus.
    pub fn status(&self) -> Option<StatusSnapshot> {
        let stream = self.stream();
        stream.status.is_seeded().then(|| stream.status.current())
    }

    /// Put an event of the stream that is not a host event into it: one the
    /// daemon makes itself, such as `init`, or an error with a tag of its
    /// own. The mapper takes note of it, as of every event of the stream.
    pub fn send_event(&self, event: Event, turn_id: Option<&str>) {
        let mut stream = self.stream();
        stream.mapper.observe(&event);
        self.emit(&mut stream, event, turn_id);
    }

    /// Take note of an event the host leaves out of the stream, such as the
    /// failure of a turn nobody asked for, so the turn's result tells it.
    pub fn observe_event(&self, event: &Event) {
        self.stream().mapper.observe(event);
    }

    /// End the turn in progress: its result goes into the stream, built from
    /// the events the turn sent, and is returned.
    pub fn finish_turn(&self, facts: &TurnFacts<'_>, turn_id: Option<&str>) -> TurnResult {
        let mut stream = self.stream();
        let result = stream.mapper.finish_turn(facts);
        self.emit(&mut stream, Event::Result(result.clone()), turn_id);
        result
    }

    /// Drop what the turn in progress has sent, with no result: the work
    /// that held the slot ended and started no turn.
    pub fn discard_turn(&self) {
        self.stream().mapper.discard_turn();
    }

    /// Only transcript presentation is exported. In particular no approval,
    /// question, plugin callback or ownership-bearing event crosses this seam.
    fn observable(event: &ServerEvent) -> bool {
        matches!(
            event,
            ServerEvent::MessageAdded { .. }
                | ServerEvent::InputQueue { .. }
                | ServerEvent::InputDelivered { .. }
                | ServerEvent::AssistantMessageStart
                | ServerEvent::AssistantTextDelta { .. }
                | ServerEvent::AssistantThinkingDelta { .. }
                | ServerEvent::AssistantThinkingSummary { .. }
                | ServerEvent::AssistantToolUseStart { .. }
                | ServerEvent::AssistantToolUseDelta { .. }
                | ServerEvent::AssistantToolUseStop { .. }
                | ServerEvent::AssistantMessageFinished { .. }
                | ServerEvent::CompactionStarted { .. }
                | ServerEvent::CompactionFinished { .. }
                | ServerEvent::CompactionFailed { .. }
                | ServerEvent::ToolOutputDelta { .. }
                | ServerEvent::ProviderRetry { .. }
        )
    }

    fn project(events: &mut Vec<ServerEvent>, mut event: ServerEvent) {
        // A wait to retry lasts until the next event of the request: an
        // observer that joins later sees only the one in progress.
        if matches!(events.last(), Some(ServerEvent::ProviderRetry { .. })) {
            events.pop();
        }
        if let ServerEvent::MessageAdded { message } = &event {
            for block in &message.content {
                if let rb_schema::transcript::ContentBlock::ToolResult { tool_use_id, .. } = block {
                    events.retain(|e| !matches!(e, ServerEvent::ToolOutputDelta { tool_use_id: id, .. } if id == tool_use_id));
                }
            }
        }
        if let ServerEvent::ToolOutputDelta {
            tool_use_id,
            text,
            skipped_bytes,
        } = &mut event
        {
            if let Some(index) = events.iter().position(|e| matches!(e, ServerEvent::ToolOutputDelta { tool_use_id: id, .. } if id == tool_use_id))
                && let ServerEvent::ToolOutputDelta { text: previous, skipped_bytes: skipped, .. } = events.remove(index) {
                    text.insert_str(0, &previous);
                    *skipped_bytes = skipped_bytes.saturating_add(skipped);
                }
            let mut cut = text.len().saturating_sub(64 * 1024);
            while !text.is_char_boundary(cut) {
                cut += 1;
            }
            text.drain(..cut);
            *skipped_bytes = skipped_bytes.saturating_add(cut as u64);
        }
        // Streaming text can arrive one character at a time. Keep its content,
        // not a second allocation and envelope for every character.
        match (events.last_mut(), &event) {
            (
                Some(ServerEvent::AssistantTextDelta { text: old }),
                ServerEvent::AssistantTextDelta { text },
            )
            | (
                Some(ServerEvent::AssistantThinkingDelta { text: old }),
                ServerEvent::AssistantThinkingDelta { text },
            ) => {
                old.push_str(text);
                return;
            }
            _ => {}
        }
        if matches!(event, ServerEvent::AssistantMessageFinished { .. })
            && let Some(start) = events
                .iter()
                .rposition(|e| matches!(e, ServerEvent::AssistantMessageStart))
        {
            events.truncate(start);
        }
        events.push(event);
    }

    pub fn seed_observation(&self, messages: &[rb_schema::transcript::TranscriptMessage]) {
        self.stream().projection.extend(
            messages
                .iter()
                .cloned()
                .map(|message| ServerEvent::MessageAdded { message }),
        );
    }

    /// Snapshot and live registration share the send lock: no gap, duplicates,
    /// input owner, interactive client or ordinary writer registration.
    pub fn observe(&self, writer: impl Into<Writer>) -> (u64, usize) {
        let writer = writer.into();
        let id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.stream();
        // A live observer needs the same bounded initial page as a saved
        // child, plus all outstanding stream events. Size only the tail and
        // clone no older content while holding the send lock.
        let history = &stream.projection;
        let committed = |event: &ServerEvent| {
            matches!(
                event,
                ServerEvent::MessageAdded { .. }
                    | ServerEvent::AssistantMessageFinished { .. }
                    | ServerEvent::CompactionFinished { .. }
            )
        };
        let messages: Vec<_> = history
            .iter()
            .filter_map(|event| match event {
                ServerEvent::MessageAdded { message }
                | ServerEvent::AssistantMessageFinished { message }
                | ServerEvent::CompactionFinished { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        use crate::session_ops::transcript::{TAIL_BYTES, page_start};
        let earlier = page_start(&messages, messages.len(), TAIL_BYTES);
        let mut skip = earlier;
        let mut events = history
            .iter()
            .filter(|e| {
                if skip > 0 && committed(e) {
                    skip -= 1;
                    return false;
                }
                true
            })
            .cloned()
            .collect::<Vec<_>>();
        if !stream.observed_queue.is_empty() {
            events.push(ServerEvent::InputQueue {
                session_id: self.session_id.clone(),
                items: stream.observed_queue.clone(),
            });
        }
        if writer.send(Arc::new(ServerMessage::Reply { id: 0, events })) {
            stream.observers.push((id, writer));
        }
        (id, earlier)
    }

    pub fn unobserve(&self, id: u64) {
        self.stream()
            .observers
            .retain(|(current, _)| *current != id);
    }

    pub fn end_observation(&self) {
        let mut stream = self.stream();
        stream.observation_closed = true;
        stream.observers.clear();
    }

    pub fn observation_closed(&self) -> bool {
        self.stream().observation_closed
    }

    pub fn observer_count(&self) -> usize {
        self.stream().observers.len()
    }

    pub fn writer_count(&self) -> usize {
        self.stream().writers.len()
    }

    /// How many attached clients may have a person at them: the terminal UI
    /// and other clients, not a headless run. A client whose connection
    /// dropped without a detach counts until the next event finds its writer
    /// closed.
    pub fn interactive_clients(&self) -> u32 {
        let count = self
            .stream()
            .writers
            .iter()
            .filter(|(_, writer, interactive)| *interactive && !writer.is_closed())
            .count();
        u32::try_from(count).unwrap_or(u32::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::mpsc;

    #[test]
    fn a_live_child_opens_with_the_same_page_as_a_finished_one_and_keeps_the_stream() {
        let bus = SessionBus::for_child("child", None);
        let history: Vec<_> = (0..12)
            .map(|_| rb_schema::transcript::TranscriptMessage::user_text("x".repeat(65536)))
            .collect();
        bus.seed_observation(&history);
        bus.send(ServerEvent::AssistantMessageStart);
        bus.send(ServerEvent::AssistantTextDelta {
            text: "pending".into(),
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_, earlier) = bus.observe(tx);
        let tail = crate::TranscriptTail::of(&history);
        assert!(earlier > 0);
        assert_eq!(earlier, tail.earlier);
        let events = rx.try_recv().unwrap().to_server_events();
        assert_eq!(events.len(), tail.messages.len() + 2);
        assert!(
            matches!(events.last(), Some(ServerEvent::AssistantTextDelta { text }) if text == "pending")
        );
    }

    #[test]
    fn child_observation_is_nonowning_even_on_empty_bus_and_orders_handoff() {
        let bus = Arc::new(SessionBus::for_child("child", None));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (id, _) = bus.observe(tx);
        assert!(!bus.has_input_owner());
        assert_eq!(bus.writer_count(), 0);
        assert_eq!(bus.interactive_clients(), 0);
        assert!(rx.try_recv().unwrap().to_server_events().is_empty());
        bus.unobserve(id);
        bus.send(ServerEvent::AssistantMessageStart);
        bus.send(ServerEvent::AssistantTextDelta {
            text: "before".into(),
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (id, _) = bus.observe(tx);
        bus.send(ServerEvent::AssistantTextDelta {
            text: "after".into(),
        });
        let snapshot = rx.try_recv().unwrap();
        assert!(
            matches!(snapshot.as_ref(), ServerMessage::Reply { events, .. }
            if matches!(&events[1], ServerEvent::AssistantTextDelta { text } if text == "before"))
        );
        assert!(matches!(&rx.try_recv().unwrap().to_server_events()[0],
            ServerEvent::AssistantTextDelta { text } if text == "after"));
        bus.send(ServerEvent::Info {
            message: "not transcript presentation".into(),
        });
        assert!(rx.try_recv().is_err());
        bus.end_observation();
        assert!(rx.is_closed());
        bus.unobserve(id);
        assert_eq!(bus.observer_count(), 0);
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(
            bus.attach(tx).is_input_owner,
            "observation never claimed the empty bus"
        );
    }

    /// An observer that joins while a request waits sees that wait and no
    /// earlier one, and one that joins after the reply sees none.
    #[test]
    fn an_observer_sees_only_the_wait_in_progress() {
        let retry = |attempt| ServerEvent::ProviderRetry {
            attempt,
            max_retries: 5,
            cause: rb_ipc::RetryCause::RateLimited,
            status: Some(429),
            reason: "rate limited".into(),
            delay_ms: 1_000,
            retry_at: 1_000,
        };
        let joined = |bus: &SessionBus| {
            let (tx, mut rx) = mpsc::unbounded_channel();
            bus.observe(tx);
            match rx.try_recv().unwrap().as_ref() {
                ServerMessage::Reply { events, .. } => events
                    .iter()
                    .filter_map(|event| match event {
                        ServerEvent::ProviderRetry { attempt, .. } => Some(*attempt),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                other => panic!("{other:?}"),
            }
        };
        let bus = SessionBus::for_child("child", None);
        bus.send(retry(1));
        bus.send(retry(2));
        assert_eq!(joined(&bus), vec![2]);
        bus.send(ServerEvent::AssistantMessageStart);
        assert_eq!(joined(&bus), Vec::<u32>::new());
    }

    #[test]
    fn fast_producers_cannot_outgrow_a_stalled_writer() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (writer, meter) = Writer::bounded(tx, 4);
        let message = Arc::new(ServerMessage::Push { event: info(0) });
        assert!(writer.send(message.clone()));
        let in_flight = rx.try_recv().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let writer = writer.clone();
                let message = message.clone();
                scope.spawn(move || {
                    for _ in 0..1000 {
                        writer.send(message.clone());
                    }
                });
            }
        });
        assert_eq!(meter.queued(), 4, "in-flight write still counts");
        assert_eq!(rx.len(), 3);
        assert!(writer.cancellation().is_cancelled());
        meter.written(&in_flight);
        assert!(
            !writer.send(message),
            "overflow is terminal, even after draining"
        );
    }

    /// A writer bounded by memory charges a small frame twice its line and
    /// the overhead, and a large one its line alone: a backlog of deltas is cut
    /// at the budget, and a large message waits beside small ones.
    #[test]
    fn a_memory_bound_charges_small_frames_their_overhead() {
        let small = |n: usize| {
            Frame::new(ServerMessage::Push {
                event: ServerEvent::AssistantTextDelta {
                    text: "x".repeat(n),
                },
            })
        };
        let delta = small(8);
        let cost = small_frame_cost(delta.size().unwrap());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (writer, meter) = Writer::bounded_by_memory(tx, 3 * cost);
        let large = small(SMALL_FRAME);
        assert!(
            writer.send_frame(&large),
            "a large frame costs no small budget"
        );
        for _ in 0..3 {
            assert!(writer.send_frame(&delta));
        }
        assert_eq!(meter.queued(), 4);
        // Writing the large one frees nothing small.
        meter.written(&rx.try_recv().unwrap());
        assert!(
            !writer.send_frame(&delta),
            "the fourth delta is past the budget"
        );
        assert!(writer.cancellation().is_cancelled());
        while let Ok(frame) = rx.try_recv() {
            meter.written(&frame);
        }
        assert_eq!(meter.state.small.load(Ordering::Relaxed), 0);
        assert_eq!(meter.state.bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn every_bounded_writer_of_an_event_shares_one_frame_and_its_line() {
        let bus = SessionBus::new("s");
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let (one, meter1) = Writer::bounded(tx1, 16);
        let (two, meter2) = Writer::bounded(tx2, 16);
        let (plain, mut rx_plain) = mpsc::unbounded_channel();
        bus.attach(one);
        bus.attach(two);
        bus.attach(plain);
        bus.send(ServerEvent::AssistantMessageStart);
        bus.send(ServerEvent::AssistantTextDelta {
            text: "token ".into(),
        });
        // Each socket writer has a header of its own, then shares the rest.
        for (rx, meter) in [(&mut rx1, &meter1), (&mut rx2, &meter2)] {
            let header = rx.try_recv().unwrap();
            assert!(matches!(
                header.message().as_ref(),
                ServerMessage::Stream(_)
            ));
            meter.written(&header);
        }
        let mut frames = 0;
        while let Ok(first) = rx1.try_recv() {
            let second = rx2.try_recv().unwrap();
            assert!(Arc::ptr_eq(&first, &second), "one frame per event");
            let line = rb_ipc::encode_line(first.message().as_ref()).unwrap();
            assert_eq!(first.line().unwrap(), line.as_bytes(), "the wire bytes");
            let message = rx_plain.try_recv().unwrap();
            assert!(Arc::ptr_eq(&message, first.message()));
            meter1.written(&first);
            meter2.written(&second);
            frames += 1;
        }
        assert!(frames >= 2);
        assert_eq!(meter1.state.bytes.load(Ordering::Relaxed), 0);
        assert_eq!(meter2.state.bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn written_frames_release_count_and_bytes() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (writer, meter) = Writer::bounded(tx, 1);
        for _ in 0..20 {
            assert!(writer.send(Arc::new(ServerMessage::Push { event: info(0) })));
            meter.written(&rx.try_recv().unwrap());
            assert_eq!(meter.queued(), 0);
            assert_eq!(meter.state.bytes.load(Ordering::Relaxed), 0);
        }
    }

    #[tokio::test]
    async fn relay_overflow_is_bounded_by_serialized_bytes() {
        // The bound of the real relay is two of the largest frames, so the
        // test takes a bound of a few kilobytes and frames of three quarters
        // of it.
        const BYTES: usize = 8 * 1024;
        let (tx, rx) = mpsc::unbounded_channel();
        let (writer, meter) = Writer::with_bound(
            tx,
            Bound {
                messages: 10,
                small: usize::MAX,
                bytes: BYTES,
            },
        );
        let mut rx = WriterReceiver { rx, meter };
        let text = "x".repeat(BYTES * 3 / 8);
        // One frame, as the bus fans an event out: one line, not three.
        let frame = Frame::new(ServerMessage::Push {
            event: ServerEvent::AssistantTextDelta { text },
        });
        assert!(writer.send_frame(&frame));
        assert!(writer.send_frame(&frame));
        assert!(!writer.send_frame(&frame));
        assert!(
            rx.recv().await.is_none(),
            "overflow abandons the relay backlog"
        );
        assert!(rx.is_closed());
    }

    #[test]
    fn first_attach_owns_input_second_does_not() {
        let bus = SessionBus::new("s1");
        let (tx1, _rx1) = mpsc::unbounded_channel();
        let (tx2, _rx2) = mpsc::unbounded_channel();

        let a = bus.attach(tx1);
        let b = bus.attach(tx2);

        assert!(a.is_input_owner);
        assert!(!b.is_input_owner);
        assert!(bus.is_input_owner(a.client_id));
        assert!(!bus.is_input_owner(b.client_id));
    }

    #[test]
    fn ownership_releases_when_owner_detaches() {
        let bus = SessionBus::new("s1");
        let (tx1, _rx1) = mpsc::unbounded_channel();
        let (tx2, _rx2) = mpsc::unbounded_channel();

        let owner = bus.attach(tx1);
        let observer = bus.attach(tx2);
        assert!(owner.is_input_owner);
        assert!(!observer.is_input_owner);

        bus.detach(owner.client_id);
        // Existing observer doesn't auto-promote — it has to re-attach
        // to claim. This matches "first attach wins" semantics.
        assert!(!bus.is_input_owner(observer.client_id));

        let (tx3, _rx3) = mpsc::unbounded_channel();
        let new_attacher = bus.attach(tx3);
        assert!(new_attacher.is_input_owner);
    }

    /// The session ends on the detach that takes its last holder away, and
    /// only on that one: a client whose writer died holds until it detaches,
    /// a hold counts like a client, and a second detach of one id is no edge.
    #[test]
    fn only_the_last_holder_leaving_is_the_edge() {
        let bus = SessionBus::new("s1");
        let (tx1, rx1) = mpsc::unbounded_channel();
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let first = bus.attach(tx1);
        let second = bus.attach(tx2);
        let hold = bus.hold();
        assert_eq!(bus.holder_count(), 3);

        drop(rx1);
        bus.send(info(1));
        assert_eq!(bus.writer_count(), 1, "the dead writer is pruned");
        assert_eq!(bus.holder_count(), 3, "and still holds until it detaches");

        assert!(!bus.detach(first.client_id));
        assert!(!bus.detach(hold));
        assert!(bus.detach(second.client_id), "the last one out");
        assert!(!bus.detach(second.client_id), "an edge comes once");
        assert_eq!(bus.holder_count(), 0);
    }

    /// A hold kept for a client coming back counts until the next client
    /// attaches, which takes it over, and never as a client of its own.
    #[test]
    fn only_the_process_coming_back_takes_its_hold_over() {
        let bus = SessionBus::new("s1");
        let hold = bus.hold_for_return(Some(7), None);
        assert_eq!((bus.holder_count(), bus.client_count()), (1, 0));
        // Another program attaches alongside, and leaves the hold.
        let (tx, _rx) = mpsc::unbounded_channel();
        let viewer = bus.attach_as(
            tx,
            AttachClient {
                pid: Some(9),
                ..AttachClient::default()
            },
        );
        bus.take_return_holds(9);
        assert_eq!(bus.clients_besides(Some(7)), 1);
        assert!(!bus.detach(viewer.client_id), "the hold still holds it");
        // An attach of that process that is refused on the way (the
        // daemon never records it, so never claims) takes nothing over.
        let (tx, _rx) = mpsc::unbounded_channel();
        let refused = bus.attach_as(
            tx,
            AttachClient {
                pid: Some(7),
                ..AttachClient::default()
            },
        );
        assert!(!bus.detach(refused.client_id), "the hold still holds it");
        // The process it was kept for comes back.
        let (tx, _rx) = mpsc::unbounded_channel();
        let back = bus.attach_as(
            tx,
            AttachClient {
                pid: Some(7),
                ..AttachClient::default()
            },
        );
        assert_eq!(bus.clients_besides(Some(7)), 0, "its own client");
        bus.take_return_holds(7);
        assert_eq!((bus.holder_count(), bus.client_count()), (1, 1));
        assert!(!bus.detach(hold), "taken over already");
        assert!(bus.detach(back.client_id));
    }

    #[test]
    fn a_child_bus_says_so() {
        assert!(SessionBus::for_child("c", None).is_child());
        assert!(!SessionBus::new("s").is_child());
    }

    fn attach_instance(bus: &SessionBus, instance: Option<&str>) -> AttachHandle {
        // Ownership does not depend on the writer staying open.
        let (tx, _rx) = mpsc::unbounded_channel();
        bus.attach_as(
            tx,
            AttachClient {
                kind: ClientKind::Tui,
                instance: instance.map(str::to_string),
                pid: None,
                name: String::new(),
            },
        )
    }

    #[test]
    fn a_reservation_keeps_input_from_the_first_attacher_of_another_instance() {
        let bus = SessionBus::new("s1");
        bus.reserve_owner("tui".into(), Instant::now() + Duration::from_secs(60));

        // Reconnecting after a handoff, the read-only client is first.
        let observer = attach_instance(&bus, Some("attach"));
        assert!(!observer.is_input_owner);
        assert!(!bus.has_input_owner());
        let anonymous = attach_instance(&bus, None);
        assert!(
            !anonymous.is_input_owner,
            "no instance is not the reserved one"
        );

        let owner = attach_instance(&bus, Some("tui"));
        assert!(owner.is_input_owner, "the reserved instance owns it second");
        assert!(bus.is_input_owner(owner.client_id));
        assert_eq!(bus.owner_instance().as_deref(), Some("tui"));
    }

    #[test]
    fn the_reserved_instance_owns_input_when_it_attaches_first() {
        let bus = SessionBus::new("s1");
        bus.reserve_owner("tui".into(), Instant::now() + Duration::from_secs(60));
        let owner = attach_instance(&bus, Some("tui"));
        assert!(owner.is_input_owner);
        // The reservation is spent: when the owner leaves, the first
        // attacher is the owner again.
        bus.detach(owner.client_id);
        assert_eq!(bus.owner_instance(), None);
        assert!(attach_instance(&bus, Some("attach")).is_input_owner);
    }

    #[test]
    fn an_expired_reservation_falls_back_to_the_first_attacher() {
        let bus = SessionBus::new("s1");
        bus.reserve_owner("tui".into(), Instant::now() - Duration::from_millis(1));
        let first = attach_instance(&bus, Some("attach"));
        assert!(first.is_input_owner);
        assert_eq!(bus.owner_instance().as_deref(), Some("attach"));
    }

    #[test]
    fn without_an_instance_the_first_attacher_owns_input() {
        let bus = SessionBus::new("s1");
        let first = attach_instance(&bus, None);
        let second = attach_instance(&bus, Some("tui"));
        assert!(first.is_input_owner);
        assert!(!second.is_input_owner);
        assert_eq!(bus.owner_instance(), None);
    }

    #[test]
    fn a_headless_attach_is_not_an_interactive_client() {
        let bus = SessionBus::new("s1");
        assert_eq!(bus.interactive_clients(), 0);
        let (tui, _rx_tui) = mpsc::unbounded_channel();
        let (run, _rx_run) = mpsc::unbounded_channel();
        let (plain, _rx_plain) = mpsc::unbounded_channel();
        let tui = bus.attach_as(tui, ClientKind::Tui);
        let run = bus.attach_as(run, ClientKind::Headless);
        bus.attach(plain);
        assert_eq!(bus.writer_count(), 3);
        assert_eq!(bus.interactive_clients(), 2);

        // A detach lowers it, and the headless one never counted.
        bus.detach(run.client_id);
        assert_eq!(bus.interactive_clients(), 2);
        bus.detach(tui.client_id);
        assert_eq!(bus.interactive_clients(), 1);
    }

    #[test]
    fn a_writer_whose_connection_died_stops_counting_at_once() {
        let bus = SessionBus::new("s1");
        let (tx, rx) = mpsc::unbounded_channel();
        bus.attach_as(tx, ClientKind::Tui);
        assert_eq!(bus.interactive_clients(), 1);
        drop(rx);
        assert_eq!(bus.interactive_clients(), 0, "before any event finds it");
    }

    #[test]
    fn broadcast_reaches_every_writer() {
        let bus = SessionBus::new("s1");
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        bus.attach(tx1);
        bus.attach(tx2);

        bus.send(ServerEvent::Info {
            message: "hello".to_string(),
        });

        let got1 = rx1.try_recv().expect("rx1 received").to_server_events();
        let got2 = rx2.try_recv().expect("rx2 received").to_server_events();
        match (got1.as_slice(), got2.as_slice()) {
            ([ServerEvent::Info { message: a }], [ServerEvent::Info { message: b }]) => {
                assert_eq!(a, "hello");
                assert_eq!(b, "hello");
            }
            other => panic!("unexpected events: {other:?}"),
        }
    }

    #[test]
    fn closed_writers_are_garbage_collected() {
        let bus = SessionBus::new("s1");
        let (tx1, rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        bus.attach(tx1);
        bus.attach(tx2);
        assert_eq!(bus.writer_count(), 2);

        // Drop rx1 — the next broadcast notices the channel is closed.
        drop(rx1);

        bus.send(ServerEvent::Info {
            message: "still alive".to_string(),
        });
        assert_eq!(bus.writer_count(), 1, "closed writer pruned");
        assert!(rx2.try_recv().is_ok());
    }

    #[test]
    fn detach_removes_writer_from_fanout() {
        let bus = SessionBus::new("s1");
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let h1 = bus.attach(tx1);
        bus.attach(tx2);

        bus.detach(h1.client_id);
        bus.send(ServerEvent::Info {
            message: "after detach".to_string(),
        });

        assert!(rx1.try_recv().is_err());
        assert!(rx2.try_recv().is_ok());
    }

    fn info(n: usize) -> ServerEvent {
        ServerEvent::Info {
            message: format!("event {n}"),
        }
    }

    fn seqs(rx: &mut mpsc::UnboundedReceiver<Arc<ServerMessage>>) -> Vec<u64> {
        let mut seqs = Vec::new();
        while let Ok(message) = rx.try_recv() {
            if let ServerMessage::Event(event) = message.as_ref() {
                seqs.push(event.seq);
            }
        }
        seqs
    }

    #[test]
    fn stream_events_number_from_the_epoch_and_carry_the_session() {
        let bus = SessionBus::with_epoch("s1", 3);
        let (tx, mut rx) = mpsc::unbounded_channel();
        bus.attach(tx);
        bus.send(info(1));
        bus.send_in_turn(info(2), "turn-1");
        let base = 3u64 << 32;
        assert_eq!(bus.last_seq(), base + 2);
        let first = rx.try_recv().unwrap();
        let ServerMessage::Event(first) = first.as_ref() else {
            panic!("a stream event");
        };
        assert_eq!((first.seq, first.session_id.as_str()), (base + 1, "s1"));
        assert_eq!(first.v, rb_ipc::EVENT_VERSION);
        assert_eq!(first.turn_id, None);
        let ServerMessage::Event(second) = rx.try_recv().unwrap().as_ref().clone() else {
            panic!("a stream event");
        };
        assert_eq!(second.seq, base + 2);
        assert_eq!(second.turn_id.as_deref(), Some("turn-1"));
    }

    /// R7.9: a child agent's events carry the parent's tool call, so a
    /// client can tell which call of the parent they belong to.
    #[test]
    fn a_child_bus_stamps_the_parent_tool_call_on_its_events() {
        let parent = SessionBus::new("p");
        let child = SessionBus::for_child("c", Some("call-spawn".into()));
        let (ptx, mut prx) = mpsc::unbounded_channel();
        let (ctx, mut crx) = mpsc::unbounded_channel();
        parent.attach(ptx);
        child.attach(ctx);
        parent.send(info(1));
        child.send(info(2));
        let ServerMessage::Event(own) = prx.try_recv().unwrap().as_ref().clone() else {
            panic!("a stream event");
        };
        assert_eq!(own.parent_tool_use_id, None);
        let ServerMessage::Event(childs) = crx.try_recv().unwrap().as_ref().clone() else {
            panic!("a stream event");
        };
        assert_eq!(
            (
                childs.session_id.as_str(),
                childs.parent_tool_use_id.as_deref()
            ),
            ("c", Some("call-spawn"))
        );
    }

    #[test]
    fn a_push_takes_no_seq() {
        let bus = SessionBus::new("s1");
        let (tx, mut rx) = mpsc::unbounded_channel();
        bus.attach(tx);
        bus.send(ServerEvent::JobList {
            session_id: "s1".into(),
            jobs: Vec::new(),
        });
        assert!(matches!(
            rx.try_recv().unwrap().as_ref(),
            ServerMessage::Push { .. }
        ));
        assert_eq!(bus.last_seq(), 0);
    }

    #[test]
    fn a_writer_that_saw_part_of_the_stream_gets_the_rest_first() {
        let bus = SessionBus::with_epoch("s1", 1);
        for n in 0..5 {
            bus.send(info(n));
        }
        let base = 1u64 << 32;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_, replayed) = bus.attach_after(tx, Some(base + 3));
        assert!(replayed);
        bus.send(info(5));
        assert_eq!(seqs(&mut rx), [base + 4, base + 5, base + 6]);

        // Nothing missed: nothing to replay, and still a resume.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_, replayed) = bus.attach_after(tx, Some(base + 6));
        assert!(replayed);
        assert!(seqs(&mut rx).is_empty());

        // A writer that never saw this stream gets it from the start.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_, replayed) = bus.attach_after(tx, Some(base));
        assert!(replayed);
        assert_eq!(seqs(&mut rx).len(), 6);
    }

    #[test]
    fn a_seq_the_bus_cannot_resume_from_replays_nothing() {
        let bus = SessionBus::with_epoch("s1", 2);
        for n in 0..(KEPT_EVENTS + 10) {
            bus.send(info(n));
        }
        let base = 2u64 << 32;
        for from in [
            base + 5,             // dropped from the kept events
            (1u64 << 32) + 7,     // an earlier daemon's stream
            base + 1_000_000_000, // never sent
        ] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let (_, replayed) = bus.attach_after(tx, Some(from));
            assert!(!replayed, "{from}");
            assert!(seqs(&mut rx).is_empty());
        }
        // The oldest kept event still resumes.
        let oldest = base + 11;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_, replayed) = bus.attach_after(tx, Some(oldest - 1));
        assert!(replayed);
        assert_eq!(seqs(&mut rx).len(), KEPT_EVENTS);
    }

    /// What a socket writer of `bus` reads: its lines, decoded and resolved
    /// as a client does.
    fn read_lines(rx: &mut mpsc::UnboundedReceiver<Arc<Frame>>) -> Vec<SessionEvent> {
        let mut resolver = rb_ipc::stream::Resolver::default();
        let mut events = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            let line = std::str::from_utf8(frame.line().unwrap()).unwrap();
            match rb_ipc::decode_line::<ServerMessage>(line.trim_end()).unwrap() {
                ServerMessage::Stream(header) => resolver.header(header),
                ServerMessage::Event(mut event) => {
                    assert!(resolver.resolve(&mut event), "an event before its header");
                    events.push(event);
                }
                _ => {}
            }
        }
        events
    }

    fn whole(event: &SessionEvent) -> serde_json::Value {
        serde_json::to_value(event).unwrap()
    }

    /// The socket names the session once, in the header, and a turn only
    /// when it changes; what a client resolves from the lines is the stream
    /// the bus kept in memory.
    #[test]
    fn a_socket_writer_reads_the_whole_stream_from_short_lines() {
        let bus = SessionBus::for_child("s1", Some("call-1".into()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (socket, _meter) = Writer::bounded(tx, 64);
        let (mem, mut mem_rx) = mpsc::unbounded_channel();
        bus.attach(socket);
        bus.attach(mem);
        let delta = |text: &str| ServerEvent::AssistantTextDelta { text: text.into() };
        bus.send(info(1));
        bus.send_in_turn(ServerEvent::AssistantMessageStart, "turn-1");
        bus.send_in_turn(delta("a"), "turn-1");
        bus.send_in_turn(delta("b"), "turn-1");
        bus.send(info(2));
        bus.send_in_turn(delta("c"), "turn-2");

        let mut kept = Vec::new();
        while let Ok(message) = mem_rx.try_recv() {
            match message.as_ref() {
                ServerMessage::Event(event) => kept.push(event.clone()),
                other => panic!("an in-memory writer gets no header: {other:?}"),
            }
        }
        let same: Vec<bool> = kept.iter().map(|e| e.wire.same_turn).collect();
        assert_eq!(same, [true, false, true, true, false, false]);
        assert!(kept[2].ts.is_none() && kept[1].ts.is_some());

        let first = rx.try_recv().unwrap();
        let header = std::str::from_utf8(first.line().unwrap()).unwrap();
        assert!(header.starts_with(r#"{"kind":"stream","sid":"#), "{header}");
        let second = rx.try_recv().unwrap();
        let line = std::str::from_utf8(second.line().unwrap()).unwrap();
        assert!(!line.contains("s1") && !line.contains("call-1"), "{line}");
        let delta_line = {
            rx.try_recv().unwrap();
            let frame = rx.try_recv().unwrap();
            std::str::from_utf8(frame.line().unwrap())
                .unwrap()
                .to_string()
        };
        assert!(
            !delta_line.contains("turn") && !delta_line.contains("ts"),
            "{delta_line}"
        );

        let (tx, mut rx) = mpsc::unbounded_channel();
        let (socket, _meter) = Writer::bounded(tx, 64);
        let (_, replayed) = bus.attach_after(socket, Some(kept[0].seq));
        assert!(replayed);
        let read = read_lines(&mut rx);
        assert_eq!(
            read.iter().map(whole).collect::<Vec<_>>(),
            kept[1..].iter().map(whole).collect::<Vec<_>>()
        );
    }

    /// A writer that resumes in the middle of a turn, or joins one, learns
    /// the turn from its header: the first event it gets leaves it out.
    #[test]
    fn a_writer_that_joins_inside_a_turn_gets_the_turn_in_its_header() {
        let bus = SessionBus::new("s1");
        let delta = |text: &str| ServerEvent::AssistantTextDelta { text: text.into() };
        bus.send_in_turn(ServerEvent::AssistantMessageStart, "turn-1");
        bus.send_in_turn(delta("a"), "turn-1");
        let from = bus.last_seq();
        bus.send_in_turn(delta("b"), "turn-1");

        let (tx, mut resumed) = mpsc::unbounded_channel();
        let (socket, _meter) = Writer::bounded(tx, 64);
        assert!(bus.attach_after(socket, Some(from)).1);
        let (tx, mut joined) = mpsc::unbounded_channel();
        let (socket, _meter) = Writer::bounded(tx, 64);
        bus.attach(socket);
        bus.send_in_turn(delta("c"), "turn-1");
        bus.send(info(1));

        let turns = |events: Vec<SessionEvent>| -> Vec<Option<String>> {
            events.into_iter().map(|e| e.turn_id).collect()
        };
        let one = Some("turn-1".to_string());
        assert_eq!(
            turns(read_lines(&mut resumed)),
            [one.clone(), one.clone(), None]
        );
        assert_eq!(turns(read_lines(&mut joined)), [one, None]);
    }
}
