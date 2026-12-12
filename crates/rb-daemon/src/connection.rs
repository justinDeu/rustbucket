//! One client connection: the handshake, the read loop, and the writer
//! that drains its messages to the socket.

use crate::*;
use std::time::Duration;

/// Every message for one connection goes through this channel. The bus fans
/// a single allocation out to every attached client, so the channel carries
/// `Arc`s.
pub(crate) type ConnTx = rb_engine::bus::Writer;

/// Tell the client something outside any reply and any session's stream.
#[inline]
pub(crate) fn push(tx: &ConnTx, event: ServerEvent) {
    let _ = tx.send(Arc::new(ServerMessage::Push { event }));
}

/// Where the answer to one request goes. A request gets exactly one reply:
/// [`ReplyTo::send`] takes the handle, and a handle dropped unanswered
/// sends an empty reply, so a client that waits for it never waits forever.
pub(crate) struct ReplyTo {
    tx: Option<ConnTx>,
    id: u64,
}

impl ReplyTo {
    pub(crate) fn new(tx: &ConnTx, id: u64) -> Self {
        Self {
            tx: Some(tx.clone()),
            id,
        }
    }

    /// The connection the reply goes to, for what is pushed meanwhile.
    pub(crate) fn conn(&self) -> &ConnTx {
        self.tx
            .as_ref()
            .expect("a reply handle holds its connection")
    }

    pub(crate) fn send(mut self, events: Vec<ServerEvent>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Arc::new(ServerMessage::Reply {
                id: self.id,
                events,
            }));
        }
    }

    pub(crate) fn event(self, event: ServerEvent) {
        self.send(vec![event]);
    }

    pub(crate) fn error(self, message: String) {
        self.event(ServerEvent::Error {
            message,
            code: None,
        });
    }

    /// The events a request produced, or an `Error` if it failed.
    pub(crate) fn result(self, result: Result<Vec<ServerEvent>>) {
        match result {
            Ok(events) => {
                tracing::info!(event_count = events.len(), "request processed successfully");
                self.send(events);
            }
            Err(e) => {
                tracing::error!(id = self.id, "request processing failed");
                self.refused(e);
            }
        }
    }

    /// An `Error` for a failed request, with the code of the refusal it
    /// carries, if any.
    pub(crate) fn refused(self, error: anyhow::Error) {
        self.event(ServerEvent::Error {
            message: format!("{error:#}"),
            code: rb_engine::Refusal::code_of(&error),
        });
    }
}

impl Drop for ReplyTo {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Arc::new(ServerMessage::Reply {
                id: self.id,
                events: Vec::new(),
            }));
        }
    }
}

/// Per-connection bookkeeping for session attachments. Tracks which
/// session buses this connection is registered with so we can detach
/// cleanly on disconnect.
#[derive(Default)]
pub(crate) struct Attachments {
    /// session_id -> our client_id within that session's bus.
    pub(crate) by_session: HashMap<String, u64>,
    pub(crate) observations: HashMap<String, crate::attach::ChildWatch>,
    /// Set once the connection is tearing down. An attach that was waiting
    /// on a busy session finishes after the cleanup drained `by_session`, so
    /// it must see this and detach itself instead of leaking a writer (and
    /// input ownership) into the bus.
    pub(crate) closed: bool,
    /// The name the client gave in `Hello`. A note it sends with `Inject`
    /// comes from `client:<name>`.
    pub(crate) client: String,
    /// What kind of program the client said it is. A headless run is
    /// attached to its session and is not one of its `clients`.
    pub(crate) client_kind: rb_ipc::ClientKind,
    /// The id the client's process said in `Hello`, the same on every
    /// reconnect. The session bus keeps input for the instance that owned it
    /// before a handoff.
    pub(crate) instance: Option<String>,
    /// The tool calls of an MCP client this connection has running, by the
    /// id it named them with. They end with the connection.
    pub(crate) served_calls: HashMap<String, CancellationToken>,
    /// The client's process, from the socket's peer credentials.
    pub(crate) peer: Option<i32>,
    /// The client said it comes back on a new connection (it execs itself):
    /// its sessions wait for its process when this connection ends.
    pub(crate) returning: bool,
    /// The sessions this connection asked to close when it ends, with the
    /// hold each keeps on its session's bus. A client that dies cannot close
    /// the session it made for itself, and one that detached from it still
    /// holds it open until then.
    pub(crate) owned_sessions: HashMap<String, u64>,
}

impl Attachments {
    /// What the session bus is told of this connection's client when it
    /// attaches.
    pub(crate) fn attach_client(&self) -> rb_engine::bus::AttachClient {
        rb_engine::bus::AttachClient {
            kind: self.client_kind,
            instance: self.instance.clone(),
            pid: self.peer,
            name: self.client.clone(),
        }
    }
}

/// What the daemon says to the line a client opens with: `Welcome` to a
/// client of its protocol, and an error before it hangs up to any other.
pub(crate) async fn handshake(
    app: &SharedApp,
    build_id: &str,
    line: &str,
) -> Result<(String, String, rb_ipc::ClientKind, Option<String>), String> {
    let hello = match decode_line::<ClientMessage>(line) {
        Ok(ClientMessage::Hello(hello)) => hello,
        // A protocol 1 client sends a request first, and reads events.
        // Answer it in its own shape, so it shows why it was turned away.
        _ if decode_line::<ClientRequest>(line).is_ok() => {
            let refusal = ServerEvent::Error {
                message: protocol_refusal(1),
                code: None,
            };
            return Err(encode_line(&refusal).unwrap_or_default());
        }
        _ => {
            return Err(push_line(format!(
                "a connection opens with hello: this daemon speaks protocol {}",
                rb_ipc::PROTOCOL_VERSION
            )));
        }
    };
    if hello.protocol != rb_ipc::PROTOCOL_VERSION {
        return Err(push_line(protocol_refusal(hello.protocol)));
    }
    tracing::info!(client = %hello.client, kind = ?hello.client_kind, "client said hello");
    let (default_provider, default_model) = app.default_selection().await;
    let welcome = ServerMessage::Welcome(rb_ipc::Welcome {
        protocol: rb_ipc::PROTOCOL_VERSION,
        version: build_id.to_string(),
        default_provider: Some(default_provider),
        default_model: Some(default_model),
        requested_provider: Some(app.requested_provider().to_string()),
        login_required: Some(app.login_required().await),
        plugins: Some(
            app.client_plugins()
                .await
                .map_err(|error| push_line(error.to_string()))?,
        ),
    });
    Ok((
        encode_line(&welcome).unwrap_or_default(),
        hello.client,
        hello.client_kind,
        hello.instance,
    ))
}

fn protocol_refusal(client: u32) -> String {
    format!(
        "this daemon speaks protocol {}, the client protocol {client}. Restart the daemon \
         with the client's build (`serve kill`, then start the client again), or use the \
         client of the daemon's build",
        rb_ipc::PROTOCOL_VERSION
    )
}

fn push_line(message: String) -> String {
    encode_line(&ServerMessage::Push {
        event: ServerEvent::Error {
            message,
            code: None,
        },
    })
    .unwrap_or_default()
}

/// How the daemon bounds one connection. Production defaults are generous;
/// the tests shrink them so a violation needs no real megabytes or minutes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnLimits {
    /// The most bytes one frame (a line) may hold, reading and writing.
    /// [`rb_ipc::MAX_FRAME_BYTES`] says why the bound is what it is.
    pub frame: usize,
    /// How long the daemon waits for the `Hello` after it accepts.
    pub hello: Duration,
    /// How long one frame may take to leave the socket. A write that cannot
    /// finish in time is a client that stopped reading.
    pub write: Duration,
    /// The most memory small messages waiting for the socket writer may
    /// hold, each what `bus::small_frame_cost` charges (its text twice and
    /// a fixed overhead): a bound on what a client that stopped reading
    /// costs the daemon. 64 MiB is some 60 000 streamed deltas: minutes of a
    /// model at 100 tokens a second, under half a second of a local one at
    /// full speed.
    /// Large messages have their own bound in the writer, twice
    /// [`rb_ipc::MAX_FRAME_BYTES`] of lines, so one of the largest can wait
    /// while another is written. Past either the link is cut, and the client
    /// replays what it missed after reconnecting.
    pub queued_small: usize,
    /// How long teardown waits for the writer to finish its queue before
    /// cutting it, so a stalled reader cannot hold the connection forever.
    pub drain_grace: Duration,
    /// How long a session waits for a client that is coming back (one this
    /// daemon cut off for not reading, or one that execs itself) when its
    /// process cannot be watched. A watched one waits until it exits.
    pub reclaim: Duration,
    /// The process a test's client stands for, in place of the socket's
    /// peer, which is the test itself for every client.
    #[cfg(test)]
    pub fake_peer: Option<i32>,
}

impl Default for ConnLimits {
    fn default() -> Self {
        Self {
            frame: rb_ipc::MAX_FRAME_BYTES,
            hello: Duration::from_secs(10),
            write: Duration::from_secs(30),
            queued_small: 64 * 1024 * 1024,
            drain_grace: Duration::from_secs(10),
            reclaim: rb_engine::RECLAIM_WINDOW,
            #[cfg(test)]
            fake_peer: None,
        }
    }
}

/// Reads NDJSON frames with a byte bound: a peer that sends a line past the
/// bound fails the read instead of being buffered whole. `rb-client` keeps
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
    /// error the caller must end the connection over: the frames cannot be
    /// resynchronized past a line nobody will ever read whole.
    async fn next_line(&mut self) -> io::Result<Option<String>> {
        let oversize = || io::Error::new(io::ErrorKind::InvalidData, "frame exceeds the bound");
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
                    Err(_) => Err(io::Error::new(
                        io::ErrorKind::InvalidData,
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
                        io::Error::new(io::ErrorKind::InvalidData, "frame is not UTF-8")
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

// The connection owns its writer even if the server aborts this task.
struct AbortWriter(tokio::task::AbortHandle);
impl Drop for AbortWriter {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_connection(
    stream: UnixStream,
    app: SharedApp,
    shutdown_tx: Arc<watch::Sender<bool>>,
    mut shutdown_rx: watch::Receiver<bool>,
    connections: Arc<AtomicUsize>,
    build_id: Arc<str>,
    limits: ConnLimits,
) -> Result<()> {
    tracing::info!("new client connection");
    // Background jobs run while any client is connected, whichever session it
    // watches.
    let _client = app.register_client();
    // Who connected: a request that grants self-dev rights is refused from a
    // process the daemon started.
    let peer = known_pid(stream.peer_cred().ok().and_then(|cred| cred.pid()));
    // A test stands its clients for processes of their own.
    #[cfg(test)]
    let peer = limits.fake_peer.or(peer);
    let (read_half, mut write_half) = stream.into_split();
    let mut frames = Frames::new(read_half, limits.frame);

    // A connection that closes without a word is a liveness check: a client
    // starting the daemon, or another daemon about to claim the socket,
    // connects to see whether anyone answers. It speaks no protocol, so there
    // is nothing to refuse. One that neither speaks nor hangs up is holding a
    // registration for nothing, so the hello has a deadline.
    let opening = async {
        let first = match tokio::time::timeout(limits.hello, frames.next_line()).await {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) => {
                tracing::debug!("a client connected and closed without a hello");
                return Ok(None);
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "a client's opening frame failed the bounds");
                let _ = write_half
                    .write_all(
                        push_line(format!(
                            "this daemon reads frames of at most {} bytes: {e}",
                            limits.frame
                        ))
                        .as_bytes(),
                    )
                    .await;
                return Ok(None);
            }
            Err(_) => {
                tracing::warn!("a client did not say hello in time");
                return Ok(None);
            }
        };
        let (client, client_kind, instance) = match handshake(&app, &build_id, &first).await {
            Ok((welcome, client, kind, instance)) => {
                anyhow::ensure!(welcome.len() <= limits.frame, "welcome exceeds frame bound");
                write_half.write_all(welcome.as_bytes()).await?;
                (client, kind, instance)
            }
            Err(refusal) => {
                tracing::warn!("refused a client that does not speak this protocol");
                write_half.write_all(refusal.as_bytes()).await?;
                return Ok(None);
            }
        };

        Ok::<_, anyhow::Error>(Some((client, client_kind, instance)))
    };
    let (client, client_kind, instance) = tokio::select! {
        _ = shutdown_rx.wait_for(|shutdown| *shutdown) => return Ok(()),
        result = tokio::time::timeout(limits.hello, opening) => match result {
            Ok(Ok(Some(client))) => client,
            Ok(Err(error)) => return Err(error),
            _ => return Ok(()),
        },
    };

    // Single channel that every message for this connection goes through.
    // Replies and pushes go in directly; bus broadcasts feed it via the
    // bus's writer registration. The drain task is the only thing that
    // touches the socket, so writes are serialized in arrival order. The
    // producer-side meter bounds all unwritten messages, including the one
    // stalled on the socket. Overflow cancels both socket tasks.
    let (conn_tx, mut conn_rx) = mpsc::unbounded_channel::<Arc<rb_engine::bus::Frame>>();

    // Cut once, from either side: the writer cancels it when it gives up on
    // the client, and teardown cancels it after the grace, which drops a
    // stuck write future mid-flight instead of awaiting it forever.
    let (conn_tx, meter) = ConnTx::bounded_by_memory(conn_tx, limits.queued_small);
    let link = conn_tx.cancellation();

    // The drain task owns the socket write half exclusively. It never
    // holds a line back to wait for more: a frame that finds the queue
    // empty is written at once, so streaming stays smooth. What queued up
    // while a write was in flight goes out in the next write, all of it,
    // with runs of deltas joined (`outbox`).
    //
    // Cutting the link never drops an event on the quiet: the socket's
    // write half is dropped (the client sees the connection end), and a
    // client that reconnects resumes the session's stream, or reads its
    // transcript when the gap is past what the bus kept.
    let writer_link = link.clone();
    // Set when a write to the client timed out: it stopped reading, as one
    // whose queue overflowed did (`Writer::overflowed`), as against a client
    // that went away. Such a client is likely to come back.
    let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer_stalled = stalled.clone();
    let mut drain = tokio::spawn(async move {
        let mut writer = write_half;
        let mut batch = Vec::new();
        loop {
            let message = tokio::select! {
                biased;
                _ = writer_link.cancelled() => break,
                message = conn_rx.recv() => match message {
                    Some(message) => message,
                    None => break,
                },
            };
            let mut bytes = message.line().map_or(0, <[u8]>::len);
            batch.push(message);
            while bytes < outbox::GATHER_BYTES {
                let Ok(message) = conn_rx.try_recv() else {
                    break;
                };
                bytes += message.line().map_or(0, <[u8]>::len);
                batch.push(message);
            }
            let wrote = tokio::select! {
                _ = writer_link.cancelled() => break,
                wrote = tokio::time::timeout(
                    limits.write,
                    write_frames(&mut writer, &batch, limits.frame),
                ) => wrote,
            };
            match wrote {
                Ok(Ok(())) => {
                    for message in batch.drain(..) {
                        meter.written(&message);
                    }
                }
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "a frame could not be written to the client");
                    writer_link.cancel();
                    break;
                }
                Err(_) => {
                    tracing::warn!("cutting a client whose socket would not take a frame in time");
                    writer_stalled.store(true, Ordering::Relaxed);
                    writer_link.cancel();
                    break;
                }
            }
        }
    });

    let _abort_writer = AbortWriter(drain.abort_handle());

    let attachments: Arc<Mutex<Attachments>> = Arc::new(Mutex::new(Attachments {
        client,
        client_kind,
        instance,
        peer,
        ..Attachments::default()
    }));

    let result = (async {
        let mut dispatcher = Dispatcher::new(
            &app,
            &attachments,
            &conn_tx,
            &shutdown_tx,
            &connections,
            &build_id,
        )
        .with_peer(peer);
        loop {
            let line = tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        push(&conn_tx, ServerEvent::Info {
                            message: "shutting down".to_string(),
                        });
                        break;
                    }
                    continue;
                }
                // The writer gave up on this client (it stopped reading, or
                // its socket broke): the loop ends now, so teardown runs
                // instead of the next request.
                _ = link.cancelled() => {
                    break;
                }
                result = frames.next_line() => {
                    match result {
                        Ok(Some(l)) => l,
                        Ok(None) => break,
                        Err(e) => {
                            // A frame past the bound cannot be resynchronized
                            // with: say why, then end the connection.
                            push(
                                &conn_tx,
                                ServerEvent::Error {
                                    message: format!(
                                        "connection closing: frames of at most {} bytes are read: {e}",
                                        limits.frame
                                    ), code: None,
                                },
                            );
                            break;
                        }
                    }
                }
            };

            tracing::debug!(line_len = line.len(), "received request line");
            let (id, request) = match decode_line::<ClientMessage>(&line) {
                Ok(ClientMessage::Request { id, request }) => {
                    tracing::info!(id, request = request.kind_name(), "parsed request");
                    (id, request)
                }
                Ok(ClientMessage::Hello(_)) => {
                    push(
                        &conn_tx,
                        ServerEvent::Error {
                            message: "hello comes once, first".to_string(), code: None,
                        },
                    );
                    continue;
                }
                Err(e) => {
                    tracing::error!(kind = ?e.classify(), line = e.line(), column = e.column(), "failed to parse request");
                    push(
                        &conn_tx,
                        ServerEvent::Error {
                            message: format!("invalid request: {e}"), code: None,
                        },
                    );
                    continue;
                }
            };

            if let Flow::Stop = dispatcher
                .dispatch(request, ReplyTo::new(&conn_tx, id))
                .await
            {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await;

    // Detach from every bus we registered with so the bus stops trying
    // to send to a closed channel.
    let (to_detach, owned, instance, returning) = {
        let mut attachments = attachments.lock().await;
        attachments.closed = true;
        attachments.observations.clear();
        for call in attachments.served_calls.values() {
            call.cancel();
        }
        (
            attachments.by_session.drain().collect::<Vec<_>>(),
            attachments.owned_sessions.drain().collect::<Vec<_>>(),
            attachments.instance.clone(),
            attachments.returning,
        )
    };
    // Why the connection ended decides what its sessions do. A daemon that
    // shuts down (a handoff among the ways) ends no session: it saves them,
    // or hands them over. A client the daemon cut off for not reading, or
    // one that said it comes back (it execs itself), keeps its sessions
    // while its process lives: a hold stands in for it until a client
    // attaches. A client that left, however, takes a session it was the
    // last to hold with it.
    let shutting_down = *shutdown_rx.borrow();
    let stalled = stalled.load(Ordering::Relaxed) || conn_tx.overflowed();
    let mut kept = Vec::new();
    for (session_id, client_id) in to_detach {
        if shutting_down {
            app.detach_writer(&session_id, client_id).await;
        } else if stalled || returning {
            if let Some(hold) = app
                .hold_for_return(&session_id, client_id, instance.clone(), peer)
                .await
            {
                kept.push((session_id, hold));
            }
        } else {
            release(&app, &session_id, client_id).await;
        }
    }
    if !kept.is_empty() {
        tokio::spawn(release_when_gone(
            Arc::downgrade(&app),
            kept,
            peer,
            limits.reclaim,
        ));
    }
    // The sessions the client made for itself go with it, with the calls
    // and jobs still running in them. One it closed already is not open.
    for (session_id, hold) in owned {
        // A hold another client released (`DetachClient`) is no longer this
        // connection's: the session is left to whoever holds it.
        let held = app.holds_session(&session_id, hold).await;
        app.detach_writer(&session_id, hold).await;
        if held {
            tracing::info!(session_id, "closing the session of a connection that ended");
            close_owned(&app, session_id).await;
        }
    }

    // Closing conn_tx ends the drain task once its queue is empty. A writer
    // stuck on a client that stopped reading is cut after the grace — the
    // cancel drops the in-flight write — so teardown is bounded either way.
    drop(conn_tx);
    if tokio::time::timeout(limits.drain_grace, &mut drain)
        .await
        .is_err()
    {
        tracing::warn!("cutting a writer that would not drain in time");
        link.cancel();
        let _ = drain.await;
    }

    tracing::info!("client disconnected");
    result
}

/// The peer's pid as the socket gives it, when it names a process: a peer in
/// a pid namespace the daemon cannot see comes as 0, which is no process.
fn known_pid(pid: Option<i32>) -> Option<i32> {
    pid.filter(|&pid| pid > 0)
}

/// Let go of the holds a client that is coming back left on its sessions,
/// once its process `pid` is gone (a pidfd says when), or after `fallback`
/// when the process cannot be watched. A hold the next client to attach took
/// over is gone already, and its session stays with that client.
///
/// The wait holds no engine, so it never keeps one alive: the holds are let
/// go only on an engine that is still there and not stopping. A daemon that
/// shuts down meanwhile saves the sessions itself.
pub(crate) async fn release_when_gone(
    app: std::sync::Weak<rb_engine::Engine>,
    holds: Vec<(String, u64)>,
    pid: Option<i32>,
    fallback: Duration,
) {
    match pid.map(|pid| crate::pid_watch::PidWatch::open(pid as u32)) {
        Some(Ok(watch)) => watch.exited().await,
        // The process is gone already, before the watch could open: nothing
        // is left to wait for.
        Some(Err(error))
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.raw_os_error() == Some(libc::ESRCH)) => {}
        _ => tokio::time::sleep(fallback).await,
    }
    let Some(app) = app.upgrade() else {
        return;
    };
    if app.is_stopping() {
        return;
    }
    for (session_id, hold) in holds {
        release(&app, &session_id, hold).await;
    }
}

/// Queued messages to the socket: each line within the frame bound, all of
/// them, in as few writes as their size allows.
///
/// The bound on the way out mirrors the one on the way in, so the daemon
/// never writes a frame a client of its own protocol would refuse to read.
///
/// A line is the frame's own, made once when the frame was queued and shared
/// with every other connection the frame went to, unless `outbox` joined a
/// run of deltas into one. Short lines are copied into one buffer. A long one
/// is written from where it is.
async fn write_frames<W>(
    writer: &mut W,
    frames: &[Arc<rb_engine::bus::Frame>],
    limit: usize,
) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let lines = outbox::lines(frames, limit).map_err(|e| anyhow::anyhow!("{e}"))?;
    if let [line] = lines.as_slice() {
        writer.write_all(line.bytes()).await?;
        return Ok(());
    }
    let mut buffer = Vec::new();
    for line in &lines {
        let line = line.bytes();
        if line.len() < outbox::OWN_WRITE {
            buffer.extend_from_slice(line);
            continue;
        }
        if !buffer.is_empty() {
            writer.write_all(&buffer).await?;
            buffer.clear();
        }
        writer.write_all(line).await?;
    }
    if !buffer.is_empty() {
        writer.write_all(&buffer).await?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "connection_tests.rs"]
mod connection_tests;
#[cfg(test)]
#[path = "job_connection_tests.rs"]
mod job_connection_tests;
