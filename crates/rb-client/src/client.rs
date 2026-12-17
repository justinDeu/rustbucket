use crate::daemon::{DaemonLauncher, DaemonPaths};
use anyhow::{Result, anyhow};
use rb_ipc::stream::{Resolver, SessionEvent};
use rb_ipc::{
    ClientKind, ClientMessage, ClientRequest, Hello, ServerEvent, ServerMessage, decode_line,
    encode_line,
};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, mpsc, oneshot};

use std::sync::Arc;

/// Starts the daemon when it is not running, the same way startup does.
/// Reconnect calls it before every attempt.
pub type Launcher = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send + Sync>;

/// How long a fresh connection waits for the daemon's `Welcome`.
const WELCOME_TIMEOUT: Duration = Duration::from_secs(5);

/// The id this process sends in every `Hello`, made on first use. A
/// reconnect, including one to a daemon that took over after a handoff,
/// says the same id, so the daemon can give the client its input ownership
/// back.
static INSTANCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The identity to carry across a TUI exec, just as on reconnect.
pub fn process_instance() -> &'static str {
    INSTANCE.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// Restore the private identity before any new handshake for this process.
pub fn restore_instance(instance: uuid::Uuid) -> Result<()> {
    INSTANCE
        .set(instance.to_string())
        .map_err(|_| anyhow!("client identity already initialized"))
}

/// The most messages the client lets queue up unread before it drops the
/// connection. A TUI that stopped draining its events is disconnected (and
/// replays the stream after reconnecting) instead of buffering the daemon's
/// output without end.
const MAX_INBOUND_QUEUED: usize = 16384;

/// What the daemon says about itself when a client connects: its build, and
/// what a new session needs before it opens. Each field but `version` is
/// `None` when the daemon did not say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Handshake {
    pub version: String,
    pub protocol: Option<u32>,
    /// The provider and model a session gets when the client names none.
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    /// The provider the daemon asked for at boot, registered or not. See
    /// `rb_ipc::Welcome::requested_provider`.
    pub requested_provider: Option<String>,
    /// `openai-chatgpt` has no stored sign-in. See
    /// `rb_ipc::Welcome::login_required`.
    pub login_required: Option<bool>,
    /// The plugins every client gets, bundled, installed and user: what a
    /// client that builds its UI from plugins starts from, before any session
    /// opens. See `rb_ipc::Welcome::plugins`.
    pub plugins: Option<Vec<rb_schema::plugin::PluginInfo>>,
}

/// A fresh connection and what the daemon reported about its build.
pub struct Connected {
    pub client: DaemonClient,
    pub daemon_version: Option<String>,
    /// `Some(false)` when the daemon runs another build than the caller
    /// expected.
    pub build_matches: Option<bool>,
}

/// One thing the daemon sent, as the client hands it out.
#[derive(Clone, Debug)]
pub enum Incoming {
    /// An event of a session's stream.
    Session(SessionEvent),
    /// An event outside any stream: one of a reply's events, in order, or a
    /// push.
    Server(ServerEvent),
}

/// Replies a caller of `request` waits for, by request id.
pub(crate) type Waiters = Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Vec<ServerEvent>>>>>;

/// The reply to a request sent with `DaemonLink::request_later`: its events,
/// or an error once the connection closed before the daemon answered.
pub type PendingReply = oneshot::Receiver<Vec<ServerEvent>>;

/// Register a waiter for request `id`, then `send` it. The reply's events
/// come on the receiver.
pub(crate) async fn send_for_reply(
    waiters: &Waiters,
    id: u64,
    send: impl Future<Output = Result<()>>,
) -> Result<PendingReply> {
    let (tx, rx) = oneshot::channel();
    waiters
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, tx);
    if let Err(e) = send.await {
        waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        return Err(e);
    }
    Ok(rx)
}

/// Wait for the reply to request `id`: register the waiter, then `send`.
pub(crate) async fn wait_for_reply(
    waiters: &Waiters,
    id: u64,
    send: impl Future<Output = Result<()>>,
) -> Result<Vec<ServerEvent>> {
    send_for_reply(waiters, id, send)
        .await?
        .await
        .map_err(|_| anyhow!("the daemon closed the connection before it answered"))
}

/// Hand `message` on: a reply someone waits for goes to them, anything else
/// to `feed`, a reply as its events in order. False once the inbox is gone.
pub(crate) fn route(message: ServerMessage, feed: &Feed, waiters: &Waiters) -> bool {
    match message {
        ServerMessage::Reply { id, events } => {
            let waiter = waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            match waiter {
                Some(waiter) => {
                    let _ = waiter.send(events);
                    true
                }
                None => events
                    .into_iter()
                    .all(|event| feed.send(Incoming::Server(event)).is_ok()),
            }
        }
        ServerMessage::Event(event) => feed.send(Incoming::Session(event)).is_ok(),
        ServerMessage::Push { event } => feed.send(Incoming::Server(event)).is_ok(),
        // The socket's reader resolved the stream's events with it already.
        ServerMessage::Welcome(_) | ServerMessage::Stream(_) => true,
    }
}

/// Carry the exact byte count reserved on admission. Draining an event
/// should never have to serialize the payload again.
struct Queued {
    message: Incoming,
    bytes: usize,
}

/// What the read task hands messages to: the inbox's channel, plus the count
/// of what it holds. The count is what bounds the connection: a consumer
/// that stops draining is disconnected (and replays after reconnecting)
/// instead of buffering the daemon's output without end.
pub(crate) struct Feed {
    tx: std::sync::Mutex<Option<mpsc::UnboundedSender<Queued>>>,
    backlog: Arc<AtomicUsize>,
    bytes: Arc<AtomicUsize>,
    cap: usize,
}

impl Feed {
    fn new(tx: mpsc::UnboundedSender<Queued>, backlog: Arc<AtomicUsize>) -> Self {
        Self {
            tx: std::sync::Mutex::new(Some(tx)),
            backlog,
            bytes: Arc::default(),
            cap: MAX_INBOUND_QUEUED,
        }
    }

    /// Queue `incoming`. `Err(())` once the inbox is gone.
    pub(crate) fn send(&self, incoming: Incoming) -> Result<(), ()> {
        let mut sender = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let tx = sender.as_ref().ok_or(())?;
        let result = (|| {
            let size = incoming_size(&incoming).map_err(|_| ())?;
            self.backlog
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n < self.cap).then(|| n + 1)
                })
                .map_err(|_| ())?;
            if self
                .bytes
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    n.checked_add(size)
                        .filter(|n| *n <= 2 * rb_ipc::MAX_FRAME_BYTES)
                })
                .is_err()
            {
                self.backlog.fetch_sub(1, Ordering::Relaxed);
                return Err(());
            }
            if tx
                .send(Queued {
                    message: incoming,
                    bytes: size,
                })
                .is_err()
            {
                self.backlog.fetch_sub(1, Ordering::Relaxed);
                self.bytes.fetch_sub(size, Ordering::Relaxed);
                return Err(());
            }
            Ok(())
        })();
        if result.is_err() {
            sender.take();
        }
        result
    }

    async fn closed(&self) {
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(tx) = tx {
            tx.closed().await;
        }
    }

    /// How many messages are queued but not handed out. The read task cuts
    /// the connection when this passes its cap.
    pub(crate) fn backlog(&self) -> usize {
        self.backlog.load(Ordering::Relaxed)
    }
}

fn incoming_size(incoming: &Incoming) -> serde_json::Result<usize> {
    match incoming {
        Incoming::Session(event) => rb_ipc::frame_size(event, rb_ipc::MAX_FRAME_BYTES),
        Incoming::Server(event) => rb_ipc::frame_size(event, rb_ipc::MAX_FRAME_BYTES),
    }
}

/// Reads NDJSON frames with a byte bound: a peer that sends a line past the
/// bound fails the read instead of being buffered whole. `rb-daemon` keeps
/// its own copy of this loop: the crate both ends link for the protocol,
/// `rb-ipc`, is serde-only by design.
struct Frames<R> {
    reader: BufReader<R>,
    limit: usize,
}

impl<R: tokio::io::AsyncRead + Unpin> Frames<R> {
    fn new(reader: R, limit: usize) -> Self {
        Self {
            reader: BufReader::new(reader),
            limit,
        }
    }

    /// The next line without its newline (`\r\n` loses both, like
    /// [`tokio::io::AsyncBufReadExt::lines`]), or `None` at a clean end of
    /// stream. A line longer than the bound, or one that is not UTF-8, is an
    /// error the caller ends the connection over.
    async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        let oversize =
            || std::io::Error::new(std::io::ErrorKind::InvalidData, "frame exceeds the bound");
        let mut line = Vec::new();
        loop {
            let chunk = self.reader.fill_buf().await?;
            if chunk.is_empty() {
                if line.is_empty() {
                    return Ok(None);
                }
                // A last line without its newline is still a line.
                return match String::from_utf8(line) {
                    Ok(line) => Ok(Some(line)),
                    Err(_) => Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "frame is not UTF-8",
                    )),
                };
            }
            match chunk.iter().position(|&b| b == b'\n') {
                Some(at) => {
                    if line.len() + at > self.limit {
                        return Err(oversize());
                    }
                    line.extend_from_slice(&chunk[..at]);
                    self.reader.consume(at + 1);
                    let mut line = String::from_utf8(line).map_err(|_| {
                        std::io::Error::new(std::io::ErrorKind::InvalidData, "frame is not UTF-8")
                    })?;
                    if line.ends_with('\r') {
                        line.pop();
                    }
                    return Ok(Some(line));
                }
                None => {
                    if line.len() + chunk.len() > self.limit {
                        return Err(oversize());
                    }
                    line.extend_from_slice(chunk);
                    let used = chunk.len();
                    self.reader.consume(used);
                }
            }
        }
    }
}

/// What a link received and has not handed out yet, and the last stream
/// event it handed out of each session.
pub(crate) struct Inbox {
    incoming: Mutex<mpsc::UnboundedReceiver<Queued>>,
    reading: std::sync::Mutex<Reading>,
    /// Messages the feed queued but the consumer has not taken. The read task
    /// holds the other side of the count.
    backlog: Arc<AtomicUsize>,
    bytes: Arc<AtomicUsize>,
}

#[derive(Default)]
struct Reading {
    pending: VecDeque<ServerEvent>,
    last_seq: HashMap<String, u64>,
}

impl Inbox {
    /// The feed that fills an inbox, and the inbox itself, sharing the count
    /// of what is queued.
    pub(crate) fn channel() -> (Feed, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        let backlog = Arc::new(AtomicUsize::new(0));
        let feed = Feed::new(tx, backlog.clone());
        let bytes = feed.bytes.clone();
        (
            feed,
            Self {
                incoming: Mutex::new(rx),
                reading: std::sync::Mutex::default(),
                backlog,
                bytes,
            },
        )
    }

    fn reading(&self) -> std::sync::MutexGuard<'_, Reading> {
        self.reading.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) async fn next_message(&self) -> Option<Incoming> {
        let queued = self.incoming.lock().await.recv().await?;
        Some(self.take(queued))
    }

    pub(crate) async fn try_next_message(&self) -> Option<Incoming> {
        let queued = self.incoming.lock().await.try_recv().ok()?;
        Some(self.take(queued))
    }

    fn take(&self, queued: Queued) -> Incoming {
        self.backlog.fetch_sub(1, Ordering::Relaxed);
        self.bytes.fetch_sub(queued.bytes, Ordering::Relaxed);
        if let Incoming::Session(event) = &queued.message {
            self.reading()
                .last_seq
                .insert(event.session_id.clone(), event.seq);
        }
        queued.message
    }

    pub(crate) fn last_seq(&self, session_id: &str) -> Option<u64> {
        self.reading().last_seq.get(session_id).copied()
    }

    /// Hand out `message` as the protocol 1 events it stands for: the first
    /// now, the rest on the next calls.
    fn legacy(&self, message: Incoming) -> Option<ServerEvent> {
        match message {
            Incoming::Server(event) => Some(event),
            Incoming::Session(event) => {
                let mut events = VecDeque::from(event.to_server_events());
                let first = events.pop_front();
                self.reading().pending.extend(events);
                first
            }
        }
    }

    pub(crate) async fn next_event(&self) -> Option<ServerEvent> {
        loop {
            if let Some(event) = self.reading().pending.pop_front() {
                return Some(event);
            }
            let message = self.next_message().await?;
            if let Some(event) = self.legacy(message) {
                return Some(event);
            }
        }
    }

    pub(crate) async fn try_next_event(&self) -> Option<ServerEvent> {
        loop {
            if let Some(event) = self.reading().pending.pop_front() {
                return Some(event);
            }
            let message = self.try_next_message().await?;
            if let Some(event) = self.legacy(message) {
                return Some(event);
            }
        }
    }
}

/// A connection to the daemon, speaking protocol 2. Clones share it.
#[derive(Clone)]
pub struct DaemonClient {
    /// Hold the executable of the local socket peer across file replacement
    /// and PID reuse. Only a standalone TUI may re-exec it.
    pub(crate) peer_image: Option<Arc<std::fs::File>>,
    writer: Arc<Mutex<OwnedWriteHalf>>,
    inbox: Arc<Inbox>,
    waiters: Waiters,
    next_id: Arc<AtomicU64>,
    /// Replies the reader took, of any request. The daemon answers each
    /// request exactly once.
    answered: Arc<AtomicU64>,
    socket_path: PathBuf,
    launcher: Option<Launcher>,
    /// What the daemon reported at connect.
    handshake: Option<Handshake>,
    /// What this client told the daemon it is, and tells it again when it
    /// reconnects.
    kind: ClientKind,
}

// Take the PID from the kernel before the handshake. A pathname or PID
// supplied through the protocol is never a program the client runs.
fn peer_image(stream: &UnixStream) -> Option<std::fs::File> {
    let peer = stream.peer_cred().ok()?;
    // SAFETY: geteuid has no preconditions.
    if peer.uid() != unsafe { libc::geteuid() } {
        return None;
    }
    let pid = peer.pid().filter(|pid| *pid > 0)?;
    std::fs::File::open(format!("/proc/{pid}/exe")).ok()
}

impl DaemonClient {
    /// Connect and report the build the daemon runs. `build_matches` is
    /// `None` when `expected_build` is `None`. Prints nothing: the caller
    /// decides what a mismatch means to its user.
    ///
    /// `kind` is what the client tells the daemon it is: the terminal UI, a
    /// headless run, or any other client. A session counts the first and the
    /// last as its `clients`.
    pub async fn connect(
        socket_path: &Path,
        expected_build: Option<&str>,
        kind: ClientKind,
    ) -> Result<Connected> {
        let client = Self::connect_with(socket_path, "rustbucket", kind).await?;
        let daemon_version = client.daemon_version().map(str::to_string);
        let build_matches = match (expected_build, daemon_version.as_deref()) {
            (Some(expected), Some(version)) => Some(expected == version),
            _ => None,
        };
        Ok(Connected {
            client,
            daemon_version,
            build_matches,
        })
    }

    /// Connect to the daemon at `paths.socket_path`, and remember how to
    /// start it so a reconnect can bring it back.
    pub async fn connect_supervised(
        paths: &DaemonPaths,
        launcher: &DaemonLauncher,
        expected_build: Option<&str>,
        kind: ClientKind,
    ) -> Result<Connected> {
        let mut connected = Self::connect(&paths.socket_path, expected_build, kind).await?;
        let paths = paths.clone();
        let launcher = launcher.clone();
        connected.client.set_launcher(Some(Arc::new(move || {
            let paths = paths.clone();
            let launcher = launcher.clone();
            Box::pin(async move { crate::daemon::ensure_daemon_running(&paths, &launcher).await })
        })));
        Ok(connected)
    }

    /// Connect and say hello, without printing. Fails when the daemon does
    /// not welcome this client: it speaks another protocol, or did not
    /// answer. What it reports is kept for [`DaemonClient::handshake`] and
    /// [`DaemonClient::daemon_version`].
    pub async fn connect_quiet(socket_path: &Path) -> Result<Self> {
        Self::connect_as(socket_path, "rustbucket").await
    }

    /// [`DaemonClient::connect_quiet`] as the client `name`: what it says in
    /// `Hello`, and the producer a note it sends with `Inject` comes from
    /// (`client:<name>`).
    pub async fn connect_as(socket_path: &Path, name: &str) -> Result<Self> {
        Self::connect_with(socket_path, name, ClientKind::default()).await
    }

    /// [`DaemonClient::connect_as`] saying what `kind` of client this is.
    pub async fn connect_with(socket_path: &Path, name: &str, kind: ClientKind) -> Result<Self> {
        let stream = UnixStream::connect(socket_path).await?;
        let peer_image = if kind == ClientKind::Tui {
            peer_image(&stream)
        } else {
            None
        };
        let mut client = Self::connect_stream(stream, socket_path, name, kind).await?;
        client.peer_image = peer_image.map(Arc::new);
        Ok(client)
    }

    /// Say hello over `stream`, already connected to a daemon: one end of a
    /// socket pair whose other end a daemon in this process serves.
    /// `socket_path` is where a reconnect would look, for a client that has
    /// one.
    pub async fn connect_stream(
        stream: UnixStream,
        socket_path: &Path,
        name: &str,
        kind: ClientKind,
    ) -> Result<Self> {
        let (read_half, mut write_half) = stream.into_split();
        let hello = ClientMessage::Hello(Hello {
            protocol: rb_ipc::PROTOCOL_VERSION,
            client: name.to_string(),
            client_kind: kind,
            instance: Some(process_instance().to_string()),
        });
        let hello = encode_line(&hello)?;
        anyhow::ensure!(
            hello.len() <= rb_ipc::MAX_FRAME_BYTES,
            "hello exceeds frame bound"
        );
        tokio::time::timeout(WELCOME_TIMEOUT, write_half.write_all(hello.as_bytes())).await??;
        let mut frames = Frames::new(read_half, rb_ipc::MAX_FRAME_BYTES);
        let handshake = match tokio::time::timeout(WELCOME_TIMEOUT, frames.next_line()).await {
            Ok(Ok(Some(line))) => welcome(&line)?,
            Ok(Ok(None)) => return Err(anyhow!("the daemon closed the connection at hello")),
            Ok(Err(e)) => return Err(anyhow!("not connected to the daemon: {e}")),
            Err(_) => return Err(anyhow!("the daemon did not answer hello in time")),
        };

        let waiters: Waiters = Arc::default();
        let answered = Arc::new(AtomicU64::new(0));
        let (feed, inbox) = Inbox::channel();
        tokio::spawn(read_messages(
            frames,
            feed,
            waiters.clone(),
            answered.clone(),
            MAX_INBOUND_QUEUED,
        ));
        Ok(Self {
            peer_image: None,
            writer: Arc::new(Mutex::new(write_half)),
            inbox: Arc::new(inbox),
            waiters,
            next_id: Arc::new(AtomicU64::new(1)),
            answered,
            socket_path: socket_path.to_path_buf(),
            launcher: None,
            handshake: Some(handshake),
            kind,
        })
    }

    /// Requests sent whose reply has not come yet. A reply's events reach
    /// [`DaemonClient::next_event`] before the reply counts as come.
    pub fn unanswered(&self) -> u64 {
        let sent = self.next_id.load(Ordering::Acquire) - 1;
        sent.saturating_sub(self.answered.load(Ordering::Acquire))
    }

    /// What this client told the daemon it is.
    pub fn kind(&self) -> ClientKind {
        self.kind
    }

    pub fn handshake(&self) -> Option<&Handshake> {
        self.handshake.as_ref()
    }

    pub fn daemon_version(&self) -> Option<&str> {
        self.handshake.as_ref().map(|h| h.version.as_str())
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn launcher(&self) -> Option<&Launcher> {
        self.launcher.as_ref()
    }

    pub fn set_launcher(&mut self, launcher: Option<Launcher>) {
        self.launcher = launcher;
    }

    /// Send `request`. Its reply's events come out of
    /// [`DaemonClient::next_event`] like any other.
    pub async fn send(&self, request: ClientRequest) -> Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.write(id, request).await
    }

    /// Send `request` and wait for its reply's events. They do not come out
    /// of [`DaemonClient::next_event`]. Events of a session's stream that
    /// arrive meanwhile stay queued there.
    pub async fn request(&self, request: ClientRequest) -> Result<Vec<ServerEvent>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        wait_for_reply(&self.waiters, id, self.write(id, request)).await
    }

    /// Send `request` without waiting: its reply's events come on the
    /// receiver, not out of [`DaemonClient::next_event`].
    pub async fn request_later(&self, request: ClientRequest) -> Result<PendingReply> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        send_for_reply(&self.waiters, id, self.write(id, request)).await
    }

    /// Attach to `session_id` and pick its stream up after `from_seq`, the
    /// last event this client saw. The answer is `Subscribed`, with the
    /// events since queued ahead of it when the daemon still kept them, or
    /// `AttachRejected` when the session is not live.
    pub async fn subscribe(
        &self,
        session_id: &str,
        from_seq: Option<u64>,
    ) -> Result<Vec<ServerEvent>> {
        self.request(ClientRequest::Subscribe {
            session_id: session_id.to_string(),
            from_seq,
        })
        .await
    }

    async fn write(&self, id: u64, request: ClientRequest) -> Result<()> {
        let kind = request.kind_name();
        let message = ClientMessage::Request { id, request };
        let line = rb_ipc::encode_frame(&message, rb_ipc::MAX_FRAME_BYTES)?;
        tracing::debug!(id, request = kind, bytes = line.len(), "sending request");
        let mut writer = self.writer.lock().await;
        writer
            .write_all(&line)
            .await
            .map_err(|e| anyhow!("not connected to the daemon: {e}"))?;
        writer
            .flush()
            .await
            .map_err(|e| anyhow!("not connected to the daemon: {e}"))?;
        tracing::debug!("request sent");
        Ok(())
    }

    /// The next thing the daemon sent, or `None` once the connection is
    /// gone and everything it sent was read.
    pub async fn next_message(&self) -> Option<Incoming> {
        self.inbox.next_message().await
    }

    /// Non-blocking counterpart to `next_message`.
    pub async fn try_next_message(&self) -> Option<Incoming> {
        self.inbox.try_next_message().await
    }

    /// The `seq` of the last event of `session_id`'s stream this client
    /// handed out. A reconnect resumes the stream after it.
    pub fn last_seq(&self, session_id: &str) -> Option<u64> {
        self.inbox.last_seq(session_id)
    }

    /// The next event, in the shape protocol 1 sent it: a stream event comes
    /// out as the events it stands for (see `SessionEvent::to_server_events`).
    /// `None` once the connection is gone and everything was read.
    pub async fn next_event(&self) -> Option<ServerEvent> {
        self.inbox.next_event().await
    }

    /// Non-blocking counterpart to `next_event`: returns an event that is
    /// already queued, or `None` when the queue is momentarily empty (or the
    /// channel has closed). Never awaits on the socket. Used to coalesce a
    /// burst of server events — e.g. streaming deltas — so the TUI drains all
    /// pending events and repaints once instead of once per event. A closed
    /// channel is reported the same as "empty" here; the caller observes the
    /// disconnect on its next blocking `next_event()`.
    pub async fn try_next_event(&self) -> Option<ServerEvent> {
        self.inbox.try_next_event().await
    }
}

/// The handshake in the daemon's first line, or why there is none.
fn welcome(line: &str) -> Result<Handshake> {
    match decode_line::<ServerMessage>(line) {
        Ok(ServerMessage::Welcome(welcome)) => Ok(Handshake {
            version: welcome.version,
            protocol: Some(welcome.protocol),
            default_provider: welcome.default_provider,
            default_model: welcome.default_model,
            requested_provider: welcome.requested_provider,
            login_required: welcome.login_required,
            plugins: welcome.plugins,
        }),
        Ok(ServerMessage::Push {
            event: ServerEvent::Error { message, .. },
        }) => Err(anyhow!("the daemon refused the connection: {message}")),
        Ok(_) => Err(anyhow!("the daemon did not welcome the connection")),
        // A protocol 1 daemon reads the hello as a bad request.
        Err(_) => Err(anyhow!(
            "the daemon speaks an older protocol than this client ({}). Use a matching \
             client to resume. Finish active work before switching server versions.",
            rb_ipc::PROTOCOL_VERSION
        )),
    }
}

/// Read the daemon's messages until the connection ends. A reply someone
/// waits for goes to them. Everything else goes to `feed`, a reply as its
/// events in order. A line this client cannot read (a newer message kind
/// or event type) is skipped.
///
/// Two things end the loop from this side, both by dropping the socket's
/// read half so the daemon sees the connection go: a frame past the bound,
/// and an inbox nobody drains past `queue_cap` messages (the consumer
/// replays what it missed after reconnecting).
async fn read_messages(
    mut frames: Frames<OwnedReadHalf>,
    mut feed: Feed,
    waiters: Waiters,
    answered: Arc<AtomicU64>,
    queue_cap: usize,
) {
    feed.cap = queue_cap;
    // The socket names each attached stream once: its events are made whole
    // here, in the order they came, before anyone reads them.
    let mut resolver = Resolver::default();
    tracing::debug!("read_messages task started");
    loop {
        let next = tokio::select! {
            _ = feed.closed() => break,
            next = frames.next_line() => next,
        };
        match next {
            Ok(Some(line)) => {
                let message = match decode_line::<ServerMessage>(&line) {
                    Ok(message) => match resolver.read(message) {
                        Some(message) => message,
                        None => continue,
                    },
                    Err(error) => {
                        tracing::debug!(
                            kind = ?error.classify(), line = error.line(), column = error.column(),
                            bytes = line.len(), "skipped a message this client cannot read"
                        );
                        continue;
                    }
                };
                tracing::trace!(
                    message = message.kind_name(),
                    bytes = line.len(),
                    "received a message"
                );
                let reply = matches!(message, ServerMessage::Reply { .. });
                if !route(message, &feed, &waiters) {
                    tracing::warn!("event channel closed, stopping read loop");
                    break;
                }
                if reply {
                    answered.fetch_add(1, Ordering::Release);
                }
                if feed.backlog() > queue_cap {
                    tracing::warn!(
                        queued = feed.backlog(),
                        "the inbox is not being drained, dropping the connection"
                    );
                    let _ = feed.send(Incoming::Server(ServerEvent::Error {
                        message: format!(
                            "this client fell {} messages behind reading; reconnecting replays \
                             what was missed",
                            feed.backlog()
                        ),
                        code: None,
                    }));
                    break;
                }
            }
            Ok(None) => {
                tracing::info!("read_messages task ended (clean EOF)");
                break;
            }
            // A read error (connection reset / broken pipe / invalid UTF-8)
            // used to be swallowed here: `while let Ok(Some(line))` treated Err
            // the same as a clean EOF, so callers saw next_event() return None
            // indistinguishable from a graceful shutdown. Surface it as a
            // ServerEvent::Error so the TUI can show a diagnostic instead of
            // hanging silently.
            Err(error) => {
                tracing::error!(error = %error, "socket read failed, stopping read loop");
                let _ = feed.send(Incoming::Server(ServerEvent::Error {
                    message: format!("connection lost: {error}"),
                    code: None,
                }));
                break;
            }
        }
    }
    // Dropping a split read half alone leaves the client's write half open.
    // Shut down both directions so overflow is a real disconnect, not a quiet
    // loss of events followed by requests whose replies can never arrive.
    use std::os::fd::AsRawFd;
    // SAFETY: the owned read half keeps this socket descriptor alive here.
    unsafe {
        libc::shutdown(
            frames.reader.get_ref().as_ref().as_raw_fd(),
            libc::SHUT_RDWR,
        );
    }
    // Whoever still waits for a reply gets an error: the senders drop here.
    waiters.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

#[cfg(test)]
impl DaemonClient {
    /// Build a client around an already-split writer and a hand-fed
    /// receiver, bypassing the socket handshake so the non-blocking drain can
    /// be exercised in isolation.
    fn from_parts(writer: OwnedWriteHalf, rx: Inbox) -> Self {
        Self {
            peer_image: None,
            writer: Arc::new(Mutex::new(writer)),
            inbox: Arc::new(rx),
            waiters: Arc::default(),
            next_id: Arc::new(AtomicU64::new(1)),
            answered: Arc::default(),
            socket_path: PathBuf::new(),
            launcher: None,
            handshake: None,
            kind: ClientKind::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_ipc::Welcome;
    use rb_ipc::stream::Event;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{UnixListener, UnixStream};

    /// Start the read loop on the client end of a socket pair, with the
    /// production bounds and the same inbox the client would drain.
    fn read_from(client: UnixStream) -> (Inbox, Waiters) {
        let (read_half, _write_half) = client.into_split();
        let (tx, rx) = Inbox::channel();
        let waiters: Waiters = Arc::default();
        tokio::spawn(read_messages(
            Frames::new(read_half, rb_ipc::MAX_FRAME_BYTES),
            tx,
            waiters.clone(),
            Arc::default(),
            MAX_INBOUND_QUEUED,
        ));
        (rx, waiters)
    }

    /// Start the read loop with the given bounds: a receiver for the test,
    /// and the read task's handle.
    fn read_bounded(
        client: UnixStream,
        frame: usize,
        queue_cap: usize,
    ) -> (Inbox, tokio::task::JoinHandle<()>) {
        let (read_half, _write_half) = client.into_split();
        let (tx, rx) = Inbox::channel();
        let task = tokio::spawn(read_messages(
            Frames::new(read_half, frame),
            tx,
            Arc::default(),
            Arc::default(),
            queue_cap,
        ));
        (rx, task)
    }

    #[tokio::test]
    async fn oversized_frame_and_full_feed_end_reader() {
        for (frame, cap, data) in [
            (8, 100, b"123456789".to_vec()),
            (
                1024,
                1,
                [
                    line(&stream_header()),
                    line(&stream_event(1, "a")),
                    line(&stream_event(2, "b")),
                ]
                .concat(),
            ),
        ] {
            let (mut peer, client) = UnixStream::pair().unwrap();
            let (rx, task) = read_bounded(client, frame, cap);
            peer.write_all(&data).await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
            assert!(rx.next_message().await.is_some());
            assert!(rx.next_message().await.is_none());
        }
    }

    #[test]
    fn feed_reserves_before_enqueue_and_never_exceeds_cap() {
        let (mut feed, _inbox) = Inbox::channel();
        feed.cap = 2;
        for _ in 0..2 {
            assert!(
                feed.send(Incoming::Server(ServerEvent::Info {
                    message: "x".into()
                }))
                .is_ok()
            );
        }
        for _ in 0..1000 {
            assert!(
                feed.send(Incoming::Server(ServerEvent::Info {
                    message: "x".into()
                }))
                .is_err()
            );
        }
        assert_eq!(feed.backlog(), 2);
    }

    #[tokio::test]
    async fn both_inbox_reads_release_exactly_the_bytes_the_feed_reserved() {
        let (feed, inbox) = Inbox::channel();
        let info = |message: &str| {
            Incoming::Server(ServerEvent::Info {
                message: message.into(),
            })
        };
        let large = info(&"λ\n".repeat(4096));
        let small = info("small");
        let remaining = incoming_size(&small).unwrap();
        let total = incoming_size(&large).unwrap() + remaining;
        feed.send(large).unwrap();
        feed.send(small).unwrap();
        assert_eq!(feed.bytes.load(Ordering::Relaxed), total);
        assert!(inbox.try_next_message().await.is_some());
        assert_eq!(feed.bytes.load(Ordering::Relaxed), remaining);
        assert_eq!(feed.backlog(), 1);
        assert!(inbox.next_message().await.is_some());
        assert_eq!(feed.bytes.load(Ordering::Relaxed), 0);
        assert_eq!(feed.backlog(), 0);
        assert!(inbox.try_next_message().await.is_none());
        assert_eq!(feed.bytes.load(Ordering::Relaxed), 0);
    }

    fn line(message: &ServerMessage) -> Vec<u8> {
        encode_line(message).unwrap().into_bytes()
    }

    fn stream_event(seq: u64, text: &str) -> ServerMessage {
        ServerMessage::Event(SessionEvent {
            v: rb_ipc::EVENT_VERSION,
            seq,
            ts: None,
            session_id: "s1".into(),
            turn_id: None,
            parent_tool_use_id: None,
            event: Event::TextDelta { text: text.into() },
            wire: rb_ipc::stream::Wire {
                sid: 1,
                same_turn: true,
            },
        })
    }

    /// The header of `s1`'s stream, `sid` 1, inside turn `t1`.
    fn stream_header() -> ServerMessage {
        ServerMessage::Stream(rb_ipc::stream::StreamHeader {
            sid: 1,
            v: rb_ipc::EVENT_VERSION,
            session_id: "s1".into(),
            parent_tool_use_id: None,
            turn_id: Some("t1".into()),
        })
    }

    /// The reader makes each event whole from its stream's header before
    /// anyone sees it, and skips an event whose stream it was not told of.
    #[tokio::test]
    async fn the_reader_resolves_events_from_their_stream_header() {
        let (mut peer, client) = UnixStream::pair().expect("socket pair");
        peer.write_all(&line(&stream_event(1, "orphan")))
            .await
            .unwrap();
        peer.write_all(&line(&stream_header())).await.unwrap();
        peer.write_all(&line(&stream_event(2, "a"))).await.unwrap();
        peer.shutdown().await.unwrap();

        let (rx, _) = read_from(client);
        let Some(Incoming::Session(event)) = rx.next_message().await else {
            panic!("the event after the header");
        };
        assert_eq!(event.seq, 2);
        assert_eq!(event.v, rb_ipc::EVENT_VERSION);
        assert_eq!(event.session_id, "s1");
        assert_eq!(event.turn_id.as_deref(), Some("t1"));
        assert!(rx.next_message().await.is_none(), "the orphan was skipped");
    }

    // Regression: a socket read error (here invalid UTF-8, a stand-in for a
    // connection reset / broken pipe) must be surfaced as ServerEvent::Error.
    // Previously `while let Ok(Some(line)) = lines.next_line().await` treated
    // the Err the same as a clean EOF, so the channel closed with no event and
    // callers of next_event() saw None — indistinguishable from a graceful
    // shutdown. This test fails on the old code (rx.next_message() returns None) and
    // passes once the error is surfaced.
    #[tokio::test]
    async fn read_events_surfaces_read_error_instead_of_swallowing() {
        let (mut peer, client) = UnixStream::pair().expect("socket pair");
        // Invalid UTF-8 makes next_line() return Err(InvalidData).
        peer.write_all(&[0xff, 0xfe, b'\n'])
            .await
            .expect("write bad bytes");
        peer.flush().await.expect("flush");

        let (rx, _) = read_from(client);
        let event = rx
            .next_message()
            .await
            .expect("expected an error event, not None");
        match event {
            Incoming::Server(ServerEvent::Error { message, .. }) => {
                assert!(
                    message.contains("connection lost"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected ServerEvent::Error, got {other:?}"),
        }
    }

    // The non-blocking drain used by the TUI to coalesce a burst of events:
    // `try_next_event` returns every already-queued event without awaiting,
    // then `None` once the queue empties (so the caller stops draining and
    // repaints once for the whole burst).
    #[tokio::test]
    async fn try_next_event_drains_queued_events_then_returns_none() {
        let (peer, _keepalive) = UnixStream::pair().expect("socket pair");
        let (_read_half, write_half) = peer.into_split();
        let (tx, rx) = Inbox::channel();
        let client = DaemonClient::from_parts(write_half, rx);

        // Nothing queued yet.
        assert!(client.try_next_event().await.is_none());

        // Queue a burst, as a streaming turn would.
        for i in 0..3 {
            tx.send(Incoming::Server(ServerEvent::Info {
                message: format!("delta {i}"),
            }))
            .expect("queue event");
        }

        let mut drained = Vec::new();
        while let Some(event) = client.try_next_event().await {
            drained.push(event);
        }
        assert_eq!(drained.len(), 3, "drain must return every queued event");

        // Drained dry: further polls report empty without blocking.
        assert!(client.try_next_event().await.is_none());
    }

    // Complementary: a clean EOF must still end the read loop WITHOUT emitting
    // a spurious ServerEvent::Error (only a real error should).
    #[tokio::test]
    async fn read_events_clean_eof_emits_no_error() {
        let (mut peer, client) = UnixStream::pair().expect("socket pair");
        // One valid message, then a graceful shutdown.
        peer.write_all(&line(&ServerMessage::Push {
            event: ServerEvent::Info {
                message: "hi".into(),
            },
        }))
        .await
        .expect("write line");
        peer.shutdown().await.expect("clean shutdown");

        let (rx, _) = read_from(client);
        let first = rx.next_message().await.expect("expected the Info event");
        assert!(matches!(first, Incoming::Server(ServerEvent::Info { .. })));

        // Clean EOF: channel closes, no Error event synthesised.
        assert!(
            rx.next_message().await.is_none(),
            "clean EOF must not emit a ServerEvent::Error"
        );
    }

    /// A line of a type this client does not know is skipped, not turned
    /// into an error. What follows it still arrives.
    #[tokio::test]
    async fn an_unknown_event_type_is_skipped() {
        let (mut peer, client) = UnixStream::pair().expect("socket pair");
        peer.write_all(&line(&stream_header())).await.unwrap();
        let mut future = serde_json::to_value(stream_event(1, "a")).unwrap();
        future["type"] = serde_json::json!("hologram");
        peer.write_all(format!("{future}\n").as_bytes())
            .await
            .unwrap();
        peer.write_all(b"{\"kind\":\"telepathy\"}\n").await.unwrap();
        peer.write_all(&line(&stream_event(2, "b"))).await.unwrap();
        peer.shutdown().await.unwrap();

        let (rx, _) = read_from(client);
        let Some(Incoming::Session(event)) = rx.next_message().await else {
            panic!("the known event");
        };
        assert_eq!(event.seq, 2);
        assert!(rx.next_message().await.is_none(), "nothing fabricated");
    }

    /// A reply someone waits for goes to them alone. Other replies come out
    /// as their events, in order, among the stream.
    #[tokio::test]
    async fn a_reply_goes_to_its_waiter_or_into_the_queue() {
        let (mut peer, client) = UnixStream::pair().expect("socket pair");
        let (rx, waiters) = read_from(client);
        let (tx, waited) = oneshot::channel();
        waiters.lock().unwrap().insert(7, tx);
        let info = |m: &str| ServerEvent::Info {
            message: m.to_string(),
        };
        peer.write_all(&line(&ServerMessage::Reply {
            id: 7,
            events: vec![info("mine")],
        }))
        .await
        .unwrap();
        peer.write_all(&line(&ServerMessage::Reply {
            id: 8,
            events: vec![info("one"), info("two")],
        }))
        .await
        .unwrap();
        let waited = waited.await.unwrap();
        assert!(matches!(&waited[..], [ServerEvent::Info { message }] if message == "mine"));
        for want in ["one", "two"] {
            let Some(Incoming::Server(ServerEvent::Info { message })) = rx.next_message().await
            else {
                panic!("a queued reply event");
            };
            assert_eq!(message, want);
        }
    }

    /// `next_event` hands a stream event out as the events it stands for,
    /// and the client keeps the last `seq` it handed out per session.
    #[tokio::test]
    async fn next_event_reads_the_stream_in_protocol_1_shape_and_keeps_its_seq() {
        let (peer, _keepalive) = UnixStream::pair().expect("socket pair");
        let (_read_half, write_half) = peer.into_split();
        let (tx, rx) = Inbox::channel();
        let client = DaemonClient::from_parts(write_half, rx);
        let ServerMessage::Event(event) = stream_event(41, "hi") else {
            unreachable!()
        };
        tx.send(Incoming::Session(event)).unwrap();
        assert_eq!(client.last_seq("s1"), None);
        let event = client.next_event().await.unwrap();
        assert!(matches!(event, ServerEvent::AssistantTextDelta { text } if text == "hi"));
        assert_eq!(client.last_seq("s1"), Some(41));
    }

    /// The handshake: a hello goes out, the welcome fills the handshake, and
    /// a daemon that refuses the protocol fails the connect with its reason.
    #[tokio::test]
    async fn connect_says_hello_and_reads_the_welcome() {
        let dir = rb_testing::TestDir::new();
        let socket = dir.socket("d.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            for answer in [
                ServerMessage::Welcome(Welcome {
                    protocol: rb_ipc::PROTOCOL_VERSION,
                    version: "build-1".into(),
                    default_provider: Some("anthropic".into()),
                    default_model: Some("claude-sonnet-4-5".into()),
                    requested_provider: None,
                    login_required: Some(false),
                    plugins: None,
                }),
                ServerMessage::Push {
                    event: ServerEvent::Error {
                        message: "this daemon speaks protocol 9".into(),
                        code: None,
                    },
                },
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let hello = lines.next_line().await.unwrap().unwrap();
                let ClientMessage::Hello(hello) = decode_line(&hello).unwrap() else {
                    panic!("hello first");
                };
                assert_eq!(hello.protocol, rb_ipc::PROTOCOL_VERSION);
                write.write_all(&line(&answer)).await.unwrap();
            }
        });
        let connected = DaemonClient::connect(&socket, Some("build-1"), ClientKind::Client)
            .await
            .unwrap();
        assert_eq!(connected.build_matches, Some(true));
        let handshake = connected.client.handshake().unwrap();
        assert_eq!(
            handshake.default_model.as_deref(),
            Some("claude-sonnet-4-5")
        );
        let refused = DaemonClient::connect_quiet(&socket).await.err().unwrap();
        assert!(refused.to_string().contains("protocol 9"), "{refused}");
        server.await.unwrap();
    }

    /// The hello says what kind of client this is, and the client keeps it
    /// to say again when it reconnects. A client of no kind is a plain one.
    #[tokio::test]
    async fn the_hello_carries_the_kind_of_client() {
        let dir = rb_testing::TestDir::new();
        let socket = dir.socket("d.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let mut kinds = Vec::new();
            for _ in 0..3 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let hello = lines.next_line().await.unwrap().unwrap();
                kinds.push(hello);
                let welcome = ServerMessage::Welcome(Welcome {
                    protocol: rb_ipc::PROTOCOL_VERSION,
                    version: "build-1".into(),
                    default_provider: None,
                    default_model: None,
                    requested_provider: None,
                    login_required: None,
                    plugins: None,
                });
                write.write_all(&line(&welcome)).await.unwrap();
            }
            kinds
        });
        let tui = DaemonClient::connect_with(&socket, "rustbucket", ClientKind::Tui)
            .await
            .unwrap();
        assert_eq!(tui.kind(), ClientKind::Tui);
        let run = DaemonClient::connect_with(&socket, "rustbucket", ClientKind::Headless)
            .await
            .unwrap();
        assert_eq!(run.kind(), ClientKind::Headless);
        let plain = DaemonClient::connect_as(&socket, "rustbucket-send")
            .await
            .unwrap();
        assert_eq!(plain.kind(), ClientKind::Client);
        let hellos = server.await.unwrap();
        assert!(
            hellos[0].contains(r#""client_kind":"tui""#),
            "{}",
            hellos[0]
        );
        assert!(
            hellos[1].contains(r#""client_kind":"headless""#),
            "{}",
            hellos[1]
        );
        assert!(
            !hellos[2].contains("client_kind"),
            "a plain client leaves it out: {}",
            hellos[2]
        );
    }

    /// Every connection of a process says the same instance id, so a
    /// reconnect after a handoff is recognised as the client that owned the
    /// session's input.
    #[tokio::test]
    async fn every_hello_of_a_process_carries_the_same_instance() {
        let dir = rb_testing::TestDir::new();
        let socket = dir.socket("d.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let mut instances = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let hello = lines.next_line().await.unwrap().unwrap();
                let ClientMessage::Hello(hello) = decode_line(&hello).unwrap() else {
                    panic!("hello first");
                };
                instances.push(hello.instance);
                let welcome = ServerMessage::Welcome(Welcome {
                    protocol: rb_ipc::PROTOCOL_VERSION,
                    version: "build-1".into(),
                    default_provider: None,
                    default_model: None,
                    requested_provider: None,
                    login_required: None,
                    plugins: None,
                });
                write.write_all(&line(&welcome)).await.unwrap();
            }
            instances
        });
        let _first = DaemonClient::connect_with(&socket, "rustbucket", ClientKind::Tui)
            .await
            .unwrap();
        let _second = DaemonClient::connect_with(&socket, "rustbucket", ClientKind::Tui)
            .await
            .unwrap();
        let instances = server.await.unwrap();
        assert!(instances[0].is_some(), "the hello names an instance");
        assert_eq!(instances[0], instances[1]);
    }

    /// The per-client plugin set reaches the caller with the handshake.
    #[test]
    fn the_welcome_hands_the_plugin_set_to_the_handshake() {
        let welcome = serde_json::json!({
            "kind": "welcome",
            "protocol": rb_ipc::PROTOCOL_VERSION,
            "version": "build-1",
            "plugins": [{
                "name": "mine", "version": "0.0.0", "origin": {"kind": "user"},
                "root": "/c/plugins/mine", "enabled": true
            }]
        });
        let handshake = super::welcome(&welcome.to_string()).unwrap();
        let plugins = handshake.plugins.expect("a plugin set");
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].name, "mine");
        assert!(plugins[0].enabled);

        let older = serde_json::json!({
            "kind": "welcome", "protocol": rb_ipc::PROTOCOL_VERSION, "version": "b"
        });
        assert_eq!(super::welcome(&older.to_string()).unwrap().plugins, None);
    }
}
