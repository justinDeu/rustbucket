//! What a client drives a daemon through. [`DaemonClient`] is the socket.
//! [`MemoryLink`] is an in-memory one, with [`MemoryDaemon`] at its other
//! end, for tests that play the daemon: it can hang up, and hand a
//! reconnect the daemon that comes after.

use crate::client::{
    DaemonClient, Feed, Handshake, Inbox, Incoming, PendingReply, Waiters, route, send_for_reply,
    wait_for_reply,
};
use crate::reconnect::{Backoff, DialError, ReconnectHandle, ResumeTarget, Target};
use anyhow::{Result, anyhow};
use rb_ipc::stream::SessionEvent;
use rb_ipc::{ClientRequest, ServerEvent, ServerMessage};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;

/// A connection to a daemon, whatever carries it.
#[async_trait::async_trait]
pub trait DaemonLink: Send + Sync {
    /// Send `request`. Its reply's events come out of `next_event`.
    async fn send(&self, request: ClientRequest) -> Result<()>;

    /// Send `request` and wait for its reply's events, which do not come
    /// out of `next_event`.
    async fn request(&self, request: ClientRequest) -> Result<Vec<ServerEvent>>;

    /// Send `request` and return at once: its reply's events come on the
    /// receiver, not out of `next_event`, and the receiver fails when the
    /// link closes before the daemon answers. A caller that must not wait
    /// still learns how its own request went.
    async fn request_later(&self, request: ClientRequest) -> Result<PendingReply>;

    /// The next thing the daemon sent, or `None` once the link is gone and
    /// everything was read.
    async fn next_message(&self) -> Option<Incoming>;

    /// The next event in the shape protocol 1 sent it (see
    /// `DaemonClient::next_event`).
    async fn next_event(&self) -> Option<ServerEvent>;

    /// Non-blocking counterpart to `next_event`.
    async fn try_next_event(&self) -> Option<ServerEvent>;

    /// What the daemon said when the link opened.
    fn handshake(&self) -> Option<&Handshake>;

    /// The same-user daemon's running binary, only on a local TUI socket.
    fn peer_image(&self) -> Option<&std::fs::File> {
        None
    }

    /// The `seq` of the last event of `session_id`'s stream handed out.
    fn last_seq(&self, session_id: &str) -> Option<u64>;

    /// Get the session back after the link was lost: a run of attempts on
    /// a task, reported on the handle. Each attempt reaches the daemon the
    /// way this link did.
    fn reconnect(
        &self,
        resume: ResumeTarget,
        backoff: Backoff,
        max_attempts: u32,
        after_restart: bool,
        expected_build: Option<String>,
    ) -> ReconnectHandle;

    fn daemon_version(&self) -> Option<&str> {
        self.handshake().map(|h| h.version.as_str())
    }

    /// Attach to `session_id` and pick its stream up after `from_seq`. See
    /// `DaemonClient::subscribe`.
    async fn subscribe(&self, session_id: &str, from_seq: Option<u64>) -> Result<Vec<ServerEvent>> {
        self.request(ClientRequest::Subscribe {
            session_id: session_id.to_string(),
            from_seq,
        })
        .await
    }
}

#[async_trait::async_trait]
impl DaemonLink for DaemonClient {
    async fn send(&self, request: ClientRequest) -> Result<()> {
        DaemonClient::send(self, request).await
    }

    async fn request(&self, request: ClientRequest) -> Result<Vec<ServerEvent>> {
        DaemonClient::request(self, request).await
    }

    async fn request_later(&self, request: ClientRequest) -> Result<PendingReply> {
        DaemonClient::request_later(self, request).await
    }

    async fn next_message(&self) -> Option<Incoming> {
        DaemonClient::next_message(self).await
    }

    async fn next_event(&self) -> Option<ServerEvent> {
        DaemonClient::next_event(self).await
    }

    async fn try_next_event(&self) -> Option<ServerEvent> {
        DaemonClient::try_next_event(self).await
    }

    fn peer_image(&self) -> Option<&std::fs::File> {
        self.peer_image.as_deref()
    }

    fn handshake(&self) -> Option<&Handshake> {
        DaemonClient::handshake(self)
    }

    fn last_seq(&self, session_id: &str) -> Option<u64> {
        DaemonClient::last_seq(self, session_id)
    }

    /// Launch the daemon if it is down (with the launcher this client was
    /// given), connect to the same socket and get the session back.
    fn reconnect(
        &self,
        resume: ResumeTarget,
        backoff: Backoff,
        max_attempts: u32,
        after_restart: bool,
        expected_build: Option<String>,
    ) -> ReconnectHandle {
        let target = Target {
            socket_path: self.socket_path().to_path_buf(),
            launcher: self.launcher().cloned(),
            expected_build,
            kind: self.kind(),
        };
        crate::reconnect::spawn(target, resume, backoff, max_attempts, after_restart)
    }
}

/// Daemons a lost [`MemoryLink`] reaches on its next attempts, in order.
type Successors = Arc<std::sync::Mutex<VecDeque<MemoryLink>>>;

/// A link to a daemon a test plays through a [`MemoryDaemon`].
pub struct MemoryLink {
    requests: mpsc::UnboundedSender<(u64, ClientRequest)>,
    inbox: Inbox,
    waiters: Waiters,
    next_id: AtomicU64,
    handshake: Handshake,
    successors: Successors,
}

/// The daemon end of a [`MemoryLink`].
pub struct MemoryDaemon {
    requests: Option<mpsc::UnboundedReceiver<(u64, ClientRequest)>>,
    feed: Option<Feed>,
    waiters: Waiters,
    successors: Successors,
}

/// A link and its daemon end, as if the daemon of build `version` had just
/// welcomed the client.
pub fn memory_link(version: &str) -> (MemoryLink, MemoryDaemon) {
    pair(version, Successors::default())
}

fn pair(version: &str, successors: Successors) -> (MemoryLink, MemoryDaemon) {
    let (requests_tx, requests_rx) = mpsc::unbounded_channel();
    let (feed, inbox) = Inbox::channel();
    let waiters = Waiters::default();
    let link = MemoryLink {
        requests: requests_tx,
        inbox,
        waiters: waiters.clone(),
        next_id: AtomicU64::new(1),
        handshake: Handshake {
            version: version.to_string(),
            protocol: Some(rb_ipc::PROTOCOL_VERSION),
            ..Handshake::default()
        },
        successors: successors.clone(),
    };
    let daemon = MemoryDaemon {
        requests: Some(requests_rx),
        feed: Some(feed),
        waiters,
        successors,
    };
    (link, daemon)
}

impl MemoryLink {
    fn write(&self, id: u64, request: ClientRequest) -> Result<()> {
        self.requests
            .send((id, request))
            .map_err(|_| anyhow!("not connected to the daemon: it hung up"))
    }
}

#[async_trait::async_trait]
impl DaemonLink for MemoryLink {
    async fn send(&self, request: ClientRequest) -> Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.write(id, request)
    }

    async fn request(&self, request: ClientRequest) -> Result<Vec<ServerEvent>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        wait_for_reply(&self.waiters, id, async { self.write(id, request) }).await
    }

    async fn request_later(&self, request: ClientRequest) -> Result<PendingReply> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        send_for_reply(&self.waiters, id, async { self.write(id, request) }).await
    }

    async fn next_message(&self) -> Option<Incoming> {
        self.inbox.next_message().await
    }

    async fn next_event(&self) -> Option<ServerEvent> {
        self.inbox.next_event().await
    }

    async fn try_next_event(&self) -> Option<ServerEvent> {
        self.inbox.try_next_event().await
    }

    fn handshake(&self) -> Option<&Handshake> {
        Some(&self.handshake)
    }

    fn last_seq(&self, session_id: &str) -> Option<u64> {
        self.inbox.last_seq(session_id)
    }

    /// Each attempt takes the next daemon [`MemoryDaemon::successor`]
    /// prepared. With none prepared the daemon is down and the attempt
    /// fails.
    fn reconnect(
        &self,
        resume: ResumeTarget,
        backoff: Backoff,
        max_attempts: u32,
        after_restart: bool,
        expected_build: Option<String>,
    ) -> ReconnectHandle {
        let successors = self.successors.clone();
        let dial = move || {
            let next = successors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            let resume = resume.clone();
            let attempt: crate::reconnect::Attempt = Box::pin(async move {
                let link = next.ok_or_else(|| DialError("the daemon is not running".into()))?;
                crate::reconnect::resume_session(Box::new(link), &resume).await
            });
            attempt
        };
        crate::reconnect::spawn_with(dial, backoff, max_attempts, after_restart, expected_build)
    }
}

impl MemoryDaemon {
    /// The next request and its id, or `None` once the link is gone or this
    /// daemon hung up.
    pub async fn next_request(&mut self) -> Option<(u64, ClientRequest)> {
        self.requests.as_mut()?.recv().await
    }

    fn send(&self, message: ServerMessage) {
        if let Some(feed) = &self.feed {
            route(message, feed, &self.waiters);
        }
    }

    pub fn reply(&self, id: u64, events: Vec<ServerEvent>) {
        self.send(ServerMessage::Reply { id, events });
    }

    pub fn push(&self, event: ServerEvent) {
        self.send(ServerMessage::Push { event });
    }

    pub fn event(&self, event: SessionEvent) {
        self.send(ServerMessage::Event(event));
    }

    /// Go away: the link reads what was sent and then its end, and what it
    /// sends fails.
    pub fn hang_up(&mut self) {
        self.feed = None;
        self.requests = None;
        // A request waiting for its reply learns there is none.
        self.waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// The daemon of build `version` the link reaches when it reconnects
    /// after losing this one. Several queue up, one per attempt.
    pub fn successor(&self, version: &str) -> MemoryDaemon {
        let (link, daemon) = pair(version, self.successors.clone());
        self.successors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(link);
        daemon
    }
}

impl Drop for MemoryDaemon {
    fn drop(&mut self) {
        self.hang_up();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reconnect::{ReattachKind, ReconnectUpdate};
    use rb_ipc::stream::Event;
    use std::time::Duration;

    fn info(message: &str) -> ServerEvent {
        ServerEvent::Info {
            message: message.to_string(),
        }
    }

    #[tokio::test]
    async fn a_memory_link_carries_requests_replies_and_the_stream() {
        let (link, mut daemon) = memory_link("build-1");
        assert_eq!(link.daemon_version(), Some("build-1"));

        link.send(ClientRequest::GetVersion).await.unwrap();
        let (id, request) = daemon.next_request().await.unwrap();
        assert!(matches!(request, ClientRequest::GetVersion));
        daemon.reply(id, vec![info("reply")]);
        daemon.event(SessionEvent {
            v: rb_ipc::EVENT_VERSION,
            seq: 9,
            ts: None,
            session_id: "s1".into(),
            turn_id: None,
            parent_tool_use_id: None,
            event: Event::Notice {
                text: "streamed".into(),
            },
            wire: Default::default(),
        });
        assert!(
            matches!(link.next_event().await, Some(ServerEvent::Info { message }) if message == "reply")
        );
        assert!(
            matches!(link.next_event().await, Some(ServerEvent::Info { message }) if message == "streamed")
        );
        assert_eq!(link.last_seq("s1"), Some(9));

        // A request waits for its own reply, which skips the queue.
        let answer = tokio::spawn(async move {
            let (id, _) = daemon.next_request().await.unwrap();
            daemon.push(info("pushed"));
            daemon.reply(id, vec![info("answer")]);
            daemon
        });
        let events = link.request(ClientRequest::ListProviders).await.unwrap();
        assert!(matches!(&events[..], [ServerEvent::Info { message }] if message == "answer"));
        assert!(
            matches!(link.next_event().await, Some(ServerEvent::Info { message }) if message == "pushed")
        );
        answer.await.unwrap();
    }

    /// A daemon that hangs up ends the link: what was sent is read, then
    /// nothing, and sending and waiting fail.
    #[tokio::test]
    async fn a_hung_up_memory_daemon_ends_the_link() {
        let (link, mut daemon) = memory_link("build-1");
        daemon.push(info("last words"));
        daemon.hang_up();
        assert!(link.next_event().await.is_some());
        assert!(link.next_event().await.is_none());
        assert!(link.send(ClientRequest::GetVersion).await.is_err());
        assert!(link.request(ClientRequest::GetVersion).await.is_err());
    }

    /// A lost memory link reconnects to the daemon prepared after it, and
    /// gets the session back the way a socket client does.
    #[tokio::test]
    async fn a_lost_memory_link_reconnects_to_its_successor() {
        let (link, mut lost) = memory_link("build-1");
        lost.hang_up();
        let mut next = lost.successor("build-2");
        tokio::spawn(async move {
            while let Some((id, request)) = next.next_request().await {
                let events = match request {
                    ClientRequest::Subscribe { .. } => vec![
                        serde_json::from_value(serde_json::json!({"Subscribed": {
                            "session_id": "s1",
                            "is_input_owner": true,
                            "replayed": true,
                            "last_seq": 3,
                        }}))
                        .unwrap(),
                    ],
                    _ => Vec::new(),
                };
                next.reply(id, events);
            }
        });
        let resume = ResumeTarget {
            session_id: "s1".into(),
            provider: "p".into(),
            model: "m".into(),
            cwd: "/".into(),
            plugin_dirs: Vec::new(),
            unlock: false,
            from_seq: Some(2),
        };
        let backoff = Backoff {
            after_restart: Duration::ZERO,
            base: Duration::from_millis(1),
            cap: Duration::from_millis(1),
            jitter: Duration::ZERO,
        };
        let mut run = link.reconnect(resume, backoff, 3, false, Some("build-2".into()));
        let done = loop {
            match run.recv().await.expect("the run ends with Done") {
                ReconnectUpdate::State(_) => {}
                ReconnectUpdate::Done(done) => break done,
            }
        };
        assert_eq!(done.kind, ReattachKind::Resumed);
        assert_eq!(done.daemon_version.as_deref(), Some("build-2"));
    }
}
