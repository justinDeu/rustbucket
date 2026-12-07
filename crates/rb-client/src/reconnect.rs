//! Reconnect after the daemon goes away.
//!
//! A daemon restart, upgrade or crash closes every client socket. The TUI
//! must not die with it: it keeps drawing, keeps what the user typed, starts
//! the daemon again through the same path startup uses, and gets the session
//! back: it picks the stream up after the last event it saw when the daemon
//! still keeps what came since, and resyncs the transcript when not.
//!
//! Three layers, from pure to effectful:
//!
//! - [`Backoff`] and [`Link`] are the state machine. No IO, no clock. Tests
//!   drive them directly.
//! - [`dial`] makes one attempt: launch the daemon if needed, connect,
//!   subscribe to the session (or reopen it from disk) and return the new
//!   client.
//! - [`spawn`] runs the attempts on a task and reports [`LinkView`] states
//!   plus the final [`Reattached`] over a channel, so the UI loop never
//!   waits on a socket.

use crate::client::{DaemonClient, Launcher};
use crate::link::DaemonLink;
use rb_ipc::{ClientRequest, ServerEvent};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Attempts before the client gives up and waits for `/reconnect`.
pub const MAX_ATTEMPTS: u32 = 8;

/// How long one attempt waits for the daemon to answer an attach or open.
/// An attach waits behind a turn in flight, so this is generous.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);

/// Delays between attempts. Attempt 1 runs at once, since a crashed daemon is
/// usually gone for good and the first launch is the likely fix. After a
/// deliberate restart the old daemon is still shutting down, so attempt 1
/// waits a moment.
#[derive(Clone, Debug)]
pub struct Backoff {
    pub after_restart: Duration,
    pub base: Duration,
    pub cap: Duration,
    /// Up to this much is added to every wait, so clients that lost the same
    /// daemon at the same moment do not retry in step.
    pub jitter: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            after_restart: Duration::from_millis(600),
            base: Duration::from_millis(400),
            cap: Duration::from_secs(5),
            jitter: Duration::from_millis(250),
        }
    }
}

impl Backoff {
    /// `wait` plus a random share of the jitter.
    pub fn jittered(&self, wait: Duration) -> Duration {
        if self.jitter.is_zero() {
            return wait;
        }
        use rand::Rng;
        let extra = rand::thread_rng().gen_range(0..=self.jitter.as_millis() as u64);
        wait + Duration::from_millis(extra)
    }

    /// The wait before `attempt` (1-based).
    pub fn delay_before(&self, attempt: u32, after_restart: bool) -> Duration {
        match attempt {
            0 | 1 if after_restart => self.after_restart,
            0 | 1 => Duration::ZERO,
            n => {
                let doublings = (n - 2).min(16);
                self.base
                    .checked_mul(1 << doublings)
                    .unwrap_or(self.cap)
                    .min(self.cap)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkPhase {
    #[default]
    Connected,
    Reconnecting,
    GaveUp,
}

/// The daemon runs a different build than this client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildMismatch {
    pub daemon: String,
    pub client: String,
}

/// What the UI shows about the daemon connection. Mirrored into the TUI
/// snapshot as `state.daemon.connection`, so Lua segments read it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkView {
    pub phase: LinkPhase,
    /// The attempt running, or about to run after `retry_in_ms`. 0 when
    /// connected.
    pub attempt: u32,
    pub max_attempts: u32,
    /// Set while waiting before `attempt`.
    pub retry_in_ms: Option<u64>,
    /// Why the last attempt failed.
    pub error: Option<String>,
    pub build_mismatch: Option<BuildMismatch>,
}

impl LinkView {
    pub fn is_connected(&self) -> bool {
        self.phase == LinkPhase::Connected
    }
}

/// `Some` when both builds are known and differ. A daemon that reported no
/// build is not flagged.
pub fn build_mismatch(daemon: Option<&str>, client: &str) -> Option<BuildMismatch> {
    let daemon = daemon?;
    (daemon != client).then(|| BuildMismatch {
        daemon: daemon.to_string(),
        client: client.to_string(),
    })
}

/// The next move of a reconnect run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Attempt { after: Duration },
    GiveUp,
}

/// The reconnect state machine.
#[derive(Clone, Debug)]
pub struct Link {
    view: LinkView,
    backoff: Backoff,
}

impl Link {
    pub fn new(max_attempts: u32, backoff: Backoff) -> Self {
        Self {
            view: LinkView {
                max_attempts,
                ..LinkView::default()
            },
            backoff,
        }
    }

    pub fn view(&self) -> &LinkView {
        &self.view
    }

    /// The connection dropped. `after_restart` is true when this client asked
    /// the daemon to shut down.
    pub fn lost(&mut self, after_restart: bool) -> Step {
        self.view.phase = LinkPhase::Reconnecting;
        self.view.attempt = 1;
        self.view.error = None;
        let after = self.backoff.delay_before(1, after_restart);
        self.view.retry_in_ms = (!after.is_zero()).then_some(after.as_millis() as u64);
        Step::Attempt { after }
    }

    /// The wait is over and the attempt is running.
    pub fn attempting(&mut self) {
        self.view.retry_in_ms = None;
    }

    /// An attempt failed. `retryable` false ends the run at once.
    pub fn attempt_failed(&mut self, error: String, retryable: bool) -> Step {
        self.view.error = Some(error);
        if !retryable || self.view.attempt >= self.view.max_attempts {
            self.view.phase = LinkPhase::GaveUp;
            self.view.retry_in_ms = None;
            return Step::GiveUp;
        }
        self.view.attempt += 1;
        let after = self.backoff.delay_before(self.view.attempt, false);
        self.view.retry_in_ms = (!after.is_zero()).then_some(after.as_millis() as u64);
        Step::Attempt { after }
    }

    /// An attempt reattached. A mismatch is flagged only when both the
    /// daemon's build and the expected one are known.
    pub fn established(&mut self, daemon_version: Option<&str>, expected_build: Option<&str>) {
        self.view.phase = LinkPhase::Connected;
        self.view.attempt = 0;
        self.view.retry_in_ms = None;
        self.view.error = None;
        self.view.build_mismatch =
            expected_build.and_then(|client| build_mismatch(daemon_version, client));
    }
}

/// How to reach the daemon again: the socket, what starts it, the build the
/// caller expects to find there, and what kind of client says hello.
#[derive(Clone)]
pub struct Target {
    pub socket_path: PathBuf,
    pub launcher: Option<Launcher>,
    pub expected_build: Option<String>,
    pub kind: rb_ipc::ClientKind,
}

/// The session to get back to.
#[derive(Clone, Debug)]
pub struct ResumeTarget {
    pub session_id: String,
    pub provider: String,
    pub model: String,
    pub cwd: String,
    /// The `--plugin-dir` entries the session was opened with: a session
    /// reopened from disk loads them again.
    pub plugin_dirs: Vec<String>,
    /// The session was unlocked by the launch (`--dangerous`): the reopen
    /// unlocks it again, since a restarted daemon lost the unlock. The mode
    /// the session is in is the saved one, not forced.
    pub unlock: bool,
    /// The last event of the session's stream the client saw.
    pub from_seq: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReattachKind {
    /// The daemon still held the session and every event since `from_seq`:
    /// they are queued on the new client, and nothing needs a resync.
    Resumed,
    /// The daemon still held the session in memory, but no longer the
    /// events: the transcript comes with the answer.
    Attached,
    /// The session came back from disk into a fresh daemon.
    Reopened,
}

/// One successful attempt.
pub struct Reattached {
    pub client: Box<dyn DaemonLink>,
    /// `Subscribed` or `SessionOpened`. The caller feeds it through its
    /// reducer, then `rest`. The stream events that came with it and after
    /// it are queued on `client`.
    pub resync: ServerEvent,
    /// The rest of the answer: the session's jobs, its roots and skills.
    pub rest: Vec<ServerEvent>,
    pub kind: ReattachKind,
    pub daemon_version: Option<String>,
}

#[derive(Debug)]
pub struct DialError(pub String);

impl std::fmt::Display for DialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl DialError {
    fn from_err(err: impl std::fmt::Display) -> Self {
        Self(err.to_string())
    }
}

/// Send `request` and wait for its answer, within [`ANSWER_TIMEOUT`]. An
/// `Error` in it fails the attempt.
async fn ask(
    client: &dyn DaemonLink,
    request: ClientRequest,
) -> Result<Vec<ServerEvent>, DialError> {
    answered(client.request(request)).await
}

/// The answer `reply` brings, within [`ANSWER_TIMEOUT`]. An `Error` in it
/// fails the attempt.
async fn answered(
    reply: impl std::future::Future<Output = anyhow::Result<Vec<ServerEvent>>>,
) -> Result<Vec<ServerEvent>, DialError> {
    let events = tokio::time::timeout(ANSWER_TIMEOUT, reply)
        .await
        .map_err(|_| DialError("the daemon did not answer in time".into()))?
        .map_err(DialError::from_err)?;
    if let Some(message) = events.iter().find_map(|event| match event {
        ServerEvent::Error { message, .. } => Some(message.clone()),
        _ => None,
    }) {
        return Err(DialError(message));
    }
    Ok(events)
}

/// The event `pick` accepts, and the others, in order.
fn split_answer(
    events: Vec<ServerEvent>,
    pick: impl Fn(&ServerEvent) -> bool,
) -> Result<(ServerEvent, Vec<ServerEvent>), DialError> {
    let mut rest = events;
    let at = rest
        .iter()
        .position(pick)
        .ok_or_else(|| DialError("the daemon's answer was not the one asked for".into()))?;
    let found = rest.remove(at);
    Ok((found, rest))
}

/// One attempt: start the daemon if needed, connect, then get the session
/// back (see [`resume_session`]).
pub async fn dial(target: &Target, resume: &ResumeTarget) -> Result<Reattached, DialError> {
    if let Some(launcher) = &target.launcher {
        launcher().await.map_err(DialError::from_err)?;
    }
    let mut client = DaemonClient::connect_with(&target.socket_path, "rustbucket", target.kind)
        .await
        .map_err(DialError::from_err)?;
    client.set_launcher(target.launcher.clone());
    resume_session(Box::new(client), resume).await
}

/// Get the session back over a fresh link. Subscribe first, because a
/// daemon that outlived the connection still holds the session and a
/// reopen from disk would replace the live one. A fresh daemon rejects the
/// subscription and the session is reopened from its record.
pub async fn resume_session(
    client: Box<dyn DaemonLink>,
    resume: &ResumeTarget,
) -> Result<Reattached, DialError> {
    let daemon_version = client.daemon_version().map(str::to_string);
    let answer = answered(client.subscribe(&resume.session_id, resume.from_seq)).await?;
    let (answer, rest) = split_answer(answer, |e| {
        matches!(
            e,
            ServerEvent::Subscribed { .. } | ServerEvent::AttachRejected { .. }
        )
    })?;
    if let ServerEvent::Subscribed { replayed, .. } = &answer {
        let kind = if *replayed {
            ReattachKind::Resumed
        } else {
            ReattachKind::Attached
        };
        return Ok(Reattached {
            client,
            resync: answer,
            rest,
            kind,
            daemon_version,
        });
    }

    let opened = ask(
        client.as_ref(),
        ClientRequest::OpenSession {
            resume: Some(resume.session_id.clone()),
            provider: resume.provider.clone(),
            model: resume.model.clone(),
            cwd: resume.cwd.clone(),
            // The resumed record already holds its roots.
            add_dirs: Vec::new(),
            plugin_dirs: resume.plugin_dirs.clone(),
            // The resumed record already holds its self-dev rights.
            self_dev: false,
            dangerous: false,
            unlock: resume.unlock,
            trust_workspace: false,
            grants: Vec::new(),
            session_id: None,
            selection_override: None,
        },
    )
    .await?;
    let (opened, rest) = split_answer(opened, |e| matches!(e, ServerEvent::SessionOpened { .. }))?;
    Ok(Reattached {
        client,
        resync: opened,
        rest,
        kind: ReattachKind::Reopened,
        daemon_version,
    })
}

pub enum ReconnectUpdate {
    State(LinkView),
    Done(Box<Reattached>),
}

/// A running reconnect. Dropping it stops the attempts.
pub struct ReconnectHandle {
    rx: mpsc::UnboundedReceiver<ReconnectUpdate>,
    task: JoinHandle<()>,
}

impl ReconnectHandle {
    /// The next update, or `None` once the run has ended.
    pub async fn recv(&mut self) -> Option<ReconnectUpdate> {
        self.rx.recv().await
    }
}

impl Drop for ReconnectHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// One attempt of a reconnect run.
pub type Attempt =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Reattached, DialError>> + Send>>;

/// Run attempts until one reattaches, the budget runs out, or the handle
/// drops. The first update is the `Reconnecting` state.
pub fn spawn(
    target: Target,
    resume: ResumeTarget,
    backoff: Backoff,
    max_attempts: u32,
    after_restart: bool,
) -> ReconnectHandle {
    let expected_build = target.expected_build.clone();
    let dial = move || {
        let target = target.clone();
        let resume = resume.clone();
        let attempt: Attempt = Box::pin(async move { dial(&target, &resume).await });
        attempt
    };
    spawn_with(dial, backoff, max_attempts, after_restart, expected_build)
}

/// [`spawn`] with each attempt made by `dial`.
pub fn spawn_with(
    dial: impl Fn() -> Attempt + Send + 'static,
    backoff: Backoff,
    max_attempts: u32,
    after_restart: bool,
    expected_build: Option<String>,
) -> ReconnectHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let mut link = Link::new(max_attempts, backoff.clone());
        let mut step = link.lost(after_restart);
        let _ = tx.send(ReconnectUpdate::State(link.view().clone()));
        loop {
            // The state that led here was sent when it was reached.
            let after = match step {
                Step::GiveUp => return,
                Step::Attempt { after } => after,
            };
            let wait = backoff.jittered(after);
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            link.attempting();
            let _ = tx.send(ReconnectUpdate::State(link.view().clone()));
            match dial().await {
                Ok(reattached) => {
                    link.established(
                        reattached.daemon_version.as_deref(),
                        expected_build.as_deref(),
                    );
                    let _ = tx.send(ReconnectUpdate::State(link.view().clone()));
                    let _ = tx.send(ReconnectUpdate::Done(Box::new(reattached)));
                    return;
                }
                Err(error) => {
                    tracing::info!(attempt = link.view().attempt, %error, "reconnect attempt failed");
                    step = link.attempt_failed(error.to_string(), true);
                    let _ = tx.send(ReconnectUpdate::State(link.view().clone()));
                }
            }
        }
    });
    ReconnectHandle { rx, task }
}

/// A scripted daemon on a Unix socket, for tests of the reconnect path. The
/// TUI's tests use it from another crate, so it is always compiled.
#[doc(hidden)]
pub mod testing {
    use super::*;
    use rb_ipc::{ClientMessage, ServerMessage, Welcome, decode_line, encode_line};
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    pub struct FakeDaemon {
        /// Answer `Subscribe` with an accept instead of a reject.
        pub holds_session: bool,
        /// With `holds_session`: the daemon still keeps the events after
        /// the client's `from_seq`.
        pub replays: bool,
        pub version: String,
        /// Requests seen, as the JSON variant name.
        pub seen: Arc<std::sync::Mutex<Vec<String>>>,
        /// The transcript the daemon returns when it reopens the session.
        pub messages: Vec<rb_ipc::TranscriptMessage>,
    }

    fn event(json: serde_json::Value) -> ServerEvent {
        serde_json::from_value(json).expect("valid event")
    }

    pub fn session_opened(messages: &[rb_ipc::TranscriptMessage]) -> ServerEvent {
        event(serde_json::json!({"SessionOpened": {
            "session_id": "s-1",
            "messages": messages,
            "permission_mode": "regular",
            "usage_total": {},
            "last_context_tokens": 0,
        }}))
    }

    fn subscribed(replayed: bool) -> ServerEvent {
        event(serde_json::json!({"Subscribed": {
            "session_id": "s-1",
            "is_input_owner": true,
            "replayed": replayed,
            "transcript": [],
            "last_seq": 7,
        }}))
    }

    fn attach_rejected() -> ServerEvent {
        event(serde_json::json!({"AttachRejected": {
            "session_id": "s-1",
            "reason": "no such session in memory",
        }}))
    }

    fn version_info(version: &str) -> ServerEvent {
        event(serde_json::json!({"VersionInfo": {"version": version}}))
    }

    fn line(message: &ServerMessage) -> Vec<u8> {
        encode_line(message).expect("encode").into_bytes()
    }

    impl FakeDaemon {
        /// Note `request` and answer it.
        fn answer(&self, request: &ClientRequest) -> Vec<ServerEvent> {
            let name = match serde_json::to_value(request).unwrap() {
                serde_json::Value::String(s) => s,
                serde_json::Value::Object(o) => o.keys().next().unwrap().clone(),
                _ => String::new(),
            };
            // An open that carries the launch flag is logged as such.
            let logged = match request {
                ClientRequest::OpenSession {
                    unlock: true,
                    dangerous: false,
                    ..
                } => format!("{name}(unlock)"),
                ClientRequest::OpenSession {
                    dangerous: true, ..
                } => format!("{name}(dangerous)"),
                _ => name.clone(),
            };
            self.seen.lock().unwrap().push(logged);
            match name.as_str() {
                "GetVersion" => vec![version_info(&self.version)],
                "Subscribe" if self.holds_session => vec![subscribed(self.replays)],
                "Subscribe" => vec![attach_rejected()],
                "OpenSession" => vec![session_opened(&self.messages)],
                _ => Vec::new(),
            }
        }
    }

    /// Play `daemon` over the in-memory link of `end`.
    pub fn serve_link(mut end: crate::link::MemoryDaemon, daemon: FakeDaemon) -> JoinHandle<()> {
        tokio::spawn(async move {
            while let Some((id, request)) = end.next_request().await {
                end.reply(id, daemon.answer(&request));
            }
        })
    }

    pub fn serve(listener: UnixListener, daemon: FakeDaemon) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (read, mut write) = stream.into_split();
                let daemon = FakeDaemon {
                    holds_session: daemon.holds_session,
                    replays: daemon.replays,
                    version: daemon.version.clone(),
                    seen: daemon.seen.clone(),
                    messages: daemon.messages.clone(),
                };
                tokio::spawn(async move {
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(text)) = lines.next_line().await {
                        let (id, request) = match decode_line::<ClientMessage>(&text) {
                            Ok(ClientMessage::Hello(_)) => {
                                let welcome = ServerMessage::Welcome(Welcome {
                                    protocol: rb_ipc::PROTOCOL_VERSION,
                                    version: daemon.version.clone(),
                                    default_provider: None,
                                    default_model: None,
                                    requested_provider: None,
                                    login_required: None,
                                    plugins: None,
                                });
                                if write.write_all(&line(&welcome)).await.is_err() {
                                    return;
                                }
                                continue;
                            }
                            Ok(ClientMessage::Request { id, request }) => (id, request),
                            Err(_) => continue,
                        };
                        let events = daemon.answer(&request);
                        let reply = ServerMessage::Reply { id, events };
                        if write.write_all(&line(&reply)).await.is_err() {
                            return;
                        }
                    }
                });
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::net::UnixListener;

    /// The build this client expects, as the caller passes it.
    const BUILD: &str = "0.1.0+test";

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    // --- Backoff -----------------------------------------------------

    #[test]
    fn first_attempt_is_immediate_unless_the_daemon_was_asked_to_stop() {
        let b = Backoff::default();
        assert_eq!(b.delay_before(1, false), Duration::ZERO);
        assert_eq!(b.delay_before(1, true), ms(600));
    }

    #[test]
    fn jitter_spreads_waits_without_shortening_them() {
        let b = Backoff::default();
        let waits: Vec<_> = (0..200).map(|_| b.jittered(ms(400))).collect();
        assert!(
            waits
                .iter()
                .all(|w| *w >= ms(400) && *w <= ms(400) + b.jitter)
        );
        assert!(
            waits.iter().any(|w| *w != waits[0]),
            "clients losing the daemon together must not retry in step"
        );
        // The first attempt of a crash recovery has no base delay. It still
        // spreads out.
        assert!(
            (0..200)
                .map(|_| b.jittered(Duration::ZERO))
                .any(|w| !w.is_zero())
        );
        let none = Backoff {
            jitter: Duration::ZERO,
            ..Backoff::default()
        };
        assert_eq!(none.jittered(ms(400)), ms(400));
    }

    #[test]
    fn delays_double_then_cap() {
        let b = Backoff::default();
        let delays: Vec<_> = (2..=8).map(|n| b.delay_before(n, false)).collect();
        assert_eq!(
            delays,
            vec![
                ms(400),
                ms(800),
                ms(1600),
                ms(3200),
                ms(5000),
                ms(5000),
                ms(5000)
            ]
        );
    }

    #[test]
    fn huge_attempt_numbers_do_not_overflow() {
        let b = Backoff::default();
        assert_eq!(b.delay_before(u32::MAX, false), b.cap);
    }

    // --- Link --------------------------------------------------------

    #[test]
    fn lost_starts_attempt_one_and_reports_reconnecting() {
        let mut link = Link::new(3, Backoff::default());
        assert_eq!(
            link.lost(false),
            Step::Attempt {
                after: Duration::ZERO
            }
        );
        let v = link.view();
        assert_eq!(v.phase, LinkPhase::Reconnecting);
        assert_eq!((v.attempt, v.max_attempts), (1, 3));
        assert_eq!(v.retry_in_ms, None);
    }

    #[test]
    fn lost_after_a_restart_request_waits_first() {
        let mut link = Link::new(3, Backoff::default());
        assert_eq!(link.lost(true), Step::Attempt { after: ms(600) });
        assert_eq!(link.view().retry_in_ms, Some(600));
        link.attempting();
        assert_eq!(link.view().retry_in_ms, None);
    }

    #[test]
    fn failures_back_off_then_give_up_at_the_bound() {
        let mut link = Link::new(3, Backoff::default());
        link.lost(false);
        assert_eq!(
            link.attempt_failed("refused".into(), true),
            Step::Attempt { after: ms(400) }
        );
        assert_eq!(link.view().attempt, 2);
        assert_eq!(link.view().retry_in_ms, Some(400));
        assert_eq!(
            link.attempt_failed("refused".into(), true),
            Step::Attempt { after: ms(800) }
        );
        assert_eq!(link.view().attempt, 3);
        assert_eq!(link.attempt_failed("refused".into(), true), Step::GiveUp);
        let v = link.view();
        assert_eq!(v.phase, LinkPhase::GaveUp);
        assert_eq!(v.error.as_deref(), Some("refused"));
        assert_eq!(v.retry_in_ms, None);
    }

    #[test]
    fn a_fatal_failure_gives_up_on_the_first_attempt() {
        let mut link = Link::new(8, Backoff::default());
        link.lost(false);
        assert_eq!(
            link.attempt_failed("no such session".into(), false),
            Step::GiveUp
        );
        assert_eq!(link.view().phase, LinkPhase::GaveUp);
    }

    #[test]
    fn established_clears_the_run_and_checks_the_build() {
        let mut link = Link::new(8, Backoff::default());
        link.lost(false);
        link.attempt_failed("refused".into(), true);
        link.established(Some(BUILD), Some(BUILD));
        let v = link.view();
        assert!(v.is_connected());
        assert_eq!((v.attempt, v.retry_in_ms, v.error.clone()), (0, None, None));
        assert_eq!(v.build_mismatch, None);

        link.lost(false);
        link.established(Some("0.0.0+other"), Some(BUILD));
        let m = link.view().build_mismatch.clone().expect("mismatch");
        assert_eq!(m.daemon, "0.0.0+other");
        assert_eq!(m.client, BUILD);
    }

    #[test]
    fn an_unknown_daemon_build_is_not_a_mismatch() {
        assert_eq!(build_mismatch(None, "1"), None);
        assert_eq!(build_mismatch(Some("1"), "1"), None);
        assert!(build_mismatch(Some("2"), "1").is_some());
    }

    fn resume() -> ResumeTarget {
        ResumeTarget {
            session_id: "s-1".into(),
            provider: "p".into(),
            model: "m".into(),
            cwd: "/tmp".into(),
            plugin_dirs: Vec::new(),
            unlock: false,
            from_seq: Some(5),
        }
    }

    fn fast() -> Backoff {
        Backoff {
            after_restart: ms(1),
            base: ms(5),
            cap: ms(20),
            jitter: Duration::ZERO,
        }
    }

    #[tokio::test]
    async fn a_fresh_daemon_reopens_the_session_from_disk() {
        let dir = rb_testing::TestDir::new();
        let path = dir.socket("d.sock");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _server = serve(
            UnixListener::bind(&path).unwrap(),
            FakeDaemon {
                holds_session: false,
                replays: false,
                version: BUILD.into(),
                seen: seen.clone(),
                messages: vec![],
            },
        );
        let target = Target {
            socket_path: path,
            launcher: None,
            expected_build: Some(BUILD.into()),
            kind: Default::default(),
        };
        let got = dial(&target, &resume()).await.expect("dial");
        assert_eq!(got.kind, ReattachKind::Reopened);
        assert!(matches!(got.resync, ServerEvent::SessionOpened { .. }));
        assert_eq!(got.daemon_version.as_deref(), Some(BUILD));
        assert_eq!(*seen.lock().unwrap(), vec!["Subscribe", "OpenSession"]);
    }

    /// The unlock is the launch's: a session opened with `--dangerous` is
    /// reopened with it after a daemon restart, and one that was not is not.
    #[tokio::test]
    async fn a_reopen_unlocks_a_session_the_launch_unlocked_without_starting_in_the_mode() {
        for dangerous in [false, true] {
            let dir = rb_testing::TestDir::new();
            let path = dir.socket("d.sock");
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let _server = serve(
                UnixListener::bind(&path).unwrap(),
                FakeDaemon {
                    holds_session: false,
                    replays: false,
                    version: BUILD.into(),
                    seen: seen.clone(),
                    messages: vec![],
                },
            );
            let target = Target {
                socket_path: path,
                launcher: None,
                expected_build: Some(BUILD.into()),
                kind: Default::default(),
            };
            let resume = ResumeTarget {
                unlock: dangerous,
                ..resume()
            };
            let got = dial(&target, &resume).await.expect("dial");
            assert_eq!(got.kind, ReattachKind::Reopened);
            let open = if dangerous {
                "OpenSession(unlock)"
            } else {
                "OpenSession"
            };
            assert_eq!(*seen.lock().unwrap(), vec!["Subscribe", open]);
        }
    }

    #[tokio::test]
    async fn a_daemon_that_kept_the_session_is_attached_not_reopened() {
        let dir = rb_testing::TestDir::new();
        let path = dir.socket("d.sock");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _server = serve(
            UnixListener::bind(&path).unwrap(),
            FakeDaemon {
                holds_session: true,
                replays: false,
                version: "0.0.0+old".into(),
                seen: seen.clone(),
                messages: vec![],
            },
        );
        let target = Target {
            socket_path: path,
            launcher: None,
            expected_build: Some(BUILD.into()),
            kind: Default::default(),
        };
        let got = dial(&target, &resume()).await.expect("dial");
        assert_eq!(got.kind, ReattachKind::Attached);
        assert_eq!(got.daemon_version.as_deref(), Some("0.0.0+old"));
        // A reopen would have replaced the live session with the saved one.
        assert!(!seen.lock().unwrap().contains(&"OpenSession".to_string()));
    }

    /// A daemon that still keeps the events since the client's last one
    /// resumes the stream: no resync, no reopen.
    #[tokio::test]
    async fn a_daemon_that_kept_the_events_resumes_the_stream() {
        let dir = rb_testing::TestDir::new();
        let path = dir.socket("d.sock");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _server = serve(
            UnixListener::bind(&path).unwrap(),
            FakeDaemon {
                holds_session: true,
                replays: true,
                version: BUILD.into(),
                seen: seen.clone(),
                messages: vec![],
            },
        );
        let target = Target {
            socket_path: path,
            launcher: None,
            expected_build: Some(BUILD.into()),
            kind: Default::default(),
        };
        let got = dial(&target, &resume()).await.expect("dial");
        assert_eq!(got.kind, ReattachKind::Resumed);
        assert!(matches!(
            got.resync,
            ServerEvent::Subscribed { replayed: true, .. }
        ));
        assert_eq!(*seen.lock().unwrap(), vec!["Subscribe"]);
    }

    #[tokio::test]
    async fn dial_fails_when_nothing_listens() {
        let dir = rb_testing::TestDir::new();
        let target = Target {
            socket_path: dir.socket("none.sock"),
            launcher: None,
            expected_build: Some(BUILD.into()),
            kind: Default::default(),
        };
        assert!(dial(&target, &resume()).await.is_err());
    }

    /// The daemon is down for the first two attempts. The launcher stands in
    /// for `ensure_daemon_running`: it brings the socket up on its third call.
    #[tokio::test]
    async fn spawn_retries_through_the_launcher_and_resyncs() {
        let dir = rb_testing::TestDir::new();
        let path = dir.socket("d.sock");
        let calls = Arc::new(AtomicU32::new(0));
        let servers: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let launcher: Launcher = {
            let calls = calls.clone();
            let path = path.clone();
            let servers = servers.clone();
            Arc::new(move || {
                let calls = calls.clone();
                let path = path.clone();
                let servers = servers.clone();
                Box::pin(async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n < 3 {
                        anyhow::bail!("daemon failed to start");
                    }
                    let listener = UnixListener::bind(&path)?;
                    servers.lock().unwrap().push(serve(
                        listener,
                        FakeDaemon {
                            holds_session: false,
                            replays: false,
                            version: BUILD.into(),
                            seen: Arc::default(),
                            messages: vec![],
                        },
                    ));
                    Ok(())
                })
            })
        };
        let mut handle = spawn(
            Target {
                socket_path: path,
                launcher: Some(launcher),
                expected_build: Some(BUILD.into()),
                kind: Default::default(),
            },
            resume(),
            fast(),
            MAX_ATTEMPTS,
            false,
        );

        let mut attempts_seen = Vec::new();
        let done = loop {
            match handle.recv().await.expect("run ends with Done") {
                ReconnectUpdate::State(v) => {
                    if attempts_seen.last() != Some(&v.attempt) {
                        attempts_seen.push(v.attempt);
                    }
                }
                ReconnectUpdate::Done(done) => break done,
            }
        };
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(attempts_seen, vec![1, 2, 3, 0]);
        assert_eq!(done.kind, ReattachKind::Reopened);
        assert!(matches!(done.resync, ServerEvent::SessionOpened { .. }));
        // The new client is live: the daemon's reply to a later request arrives.
        done.client.send(ClientRequest::GetVersion).await.unwrap();
        assert!(handle.recv().await.is_none(), "run is over after Done");
    }

    #[tokio::test]
    async fn spawn_gives_up_after_the_bound_and_says_why() {
        let dir = rb_testing::TestDir::new();
        let calls = Arc::new(AtomicU32::new(0));
        let launcher: Launcher = {
            let calls = calls.clone();
            Arc::new(move || {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("daemon failed to start")
                })
            })
        };
        let mut handle = spawn(
            Target {
                socket_path: dir.socket("d.sock"),
                launcher: Some(launcher),
                expected_build: Some(BUILD.into()),
                kind: Default::default(),
            },
            resume(),
            fast(),
            4,
            false,
        );
        let mut last = None;
        let mut gave_up_states = 0;
        while let Some(update) = handle.recv().await {
            if let ReconnectUpdate::State(v) = update {
                gave_up_states += usize::from(v.phase == LinkPhase::GaveUp);
                last = Some(v);
            } else {
                panic!("must not reconnect");
            }
        }
        // Regression: the final state used to be sent twice, so the TUI
        // announced the failure twice.
        assert_eq!(gave_up_states, 1);
        let v = last.expect("states");
        assert_eq!(v.phase, LinkPhase::GaveUp);
        assert_eq!(v.attempt, 4);
        assert_eq!(v.error.as_deref(), Some("daemon failed to start"));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn dropping_the_handle_stops_the_attempts() {
        let dir = rb_testing::TestDir::new();
        let calls = Arc::new(AtomicU32::new(0));
        let launcher: Launcher = {
            let calls = calls.clone();
            Arc::new(move || {
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("down")
                })
            })
        };
        let handle = spawn(
            Target {
                socket_path: dir.socket("d.sock"),
                launcher: Some(launcher),
                expected_build: Some(BUILD.into()),
                kind: Default::default(),
            },
            resume(),
            Backoff {
                after_restart: ms(1),
                base: ms(50),
                cap: ms(50),
                jitter: Duration::ZERO,
            },
            MAX_ATTEMPTS,
            false,
        );
        tokio::time::sleep(ms(20)).await;
        drop(handle);
        let seen = calls.load(Ordering::SeqCst);
        tokio::time::sleep(ms(200)).await;
        assert_eq!(calls.load(Ordering::SeqCst), seen);
    }
}
