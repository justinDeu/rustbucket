//! Attaching clients to a live session and observing its children.

use crate::bus::{AttachClient, AttachHandle, SessionBus};
use crate::session_ops::transcript::TranscriptTail;
use crate::{Engine, Subscription};
use anyhow::{Result, anyhow};
use rb_ipc::ClientKind;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What a client letting go of a session did to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Release {
    /// It was the last holder: the session ended.
    Ended,
    /// The session stays: something else holds it, it is a child, or it is
    /// not live.
    Kept,
    /// It was the last holder, but a swap holds admission closed: the
    /// session goes to the next daemon, or ends once a rollback reopens
    /// admission ([`Engine::wait_admission_open`], then
    /// [`Engine::close_unclaimed`]).
    Fenced,
}

/// How many saved parents a finished child's lineage is followed through.
const MAX_LINEAGE: usize = u8::MAX as usize;

impl Engine {
    /// Put a client on `bus`, the session's, with `attach`, and mark its
    /// handle with the plugin payloads the session had kept by then. The
    /// session's other clients are told of it.
    fn attach_marked(
        &self,
        session_id: &str,
        bus: &SessionBus,
        attach: impl FnOnce() -> AttachHandle,
    ) -> AttachHandle {
        let (handle, mark) = self.plugin_payloads.attach(session_id, attach);
        bus.announce_attached(handle.client_id);
        // A client that looks at the session sees the state of the last
        // read, and a change since is sent to it as soon as it is read.
        self.git_watches.attached(session_id);
        AttachHandle {
            payload_mark: mark,
            ..handle
        }
    }

    /// Attach a writer to a live session's bus and give it the newest part
    /// of the transcript, so the new client sees the context; it pages in
    /// the rest when it wants it. Returns `(AttachHandle, tail)`. Errors if
    /// the session is not open.
    pub async fn attach_writer(
        &self,
        session_id: &str,
        sender: impl Into<crate::bus::Writer>,
    ) -> Result<(AttachHandle, TranscriptTail)> {
        self.attach_writer_as(session_id, sender, ClientKind::default())
            .await
    }

    /// [`Engine::attach_writer`] for `client` (a bare [`ClientKind`] is one
    /// without an instance): a headless run is attached and is not one of
    /// the session's `clients`.
    pub async fn attach_writer_as(
        &self,
        session_id: &str,
        sender: impl Into<crate::bus::Writer>,
        client: impl Into<AttachClient>,
    ) -> Result<(AttachHandle, TranscriptTail)> {
        let sender = sender.into();
        self.wait_closed(session_id).await;
        let bus = self
            .get_bus(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let session = self
            .get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;

        // Read transcript before attaching so the new writer sees a
        // consistent snapshot — anything that arrives after attach is
        // delivered live through the bus.
        let transcript = TranscriptTail::of(&session.lock().await.messages);
        let handle = self.attach_marked(session_id, &bus, || bus.attach_as(sender, client));
        Ok((handle, transcript))
    }

    /// Attach a writer that already holds the transcript, as the client that
    /// opened the session does: no copy of it is made, and the attach does
    /// not wait for a turn that holds the session. Errors if the session is
    /// not open.
    pub async fn attach_as(
        &self,
        session_id: &str,
        sender: impl Into<crate::bus::Writer>,
        client: impl Into<AttachClient>,
    ) -> Result<AttachHandle> {
        self.wait_closed(session_id).await;
        let bus = self
            .get_bus(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let sender = sender.into();
        Ok(self.attach_marked(session_id, &bus, || bus.attach_as(sender, client)))
    }

    /// Attach a writer that saw the session's stream up to `from_seq`. When
    /// the bus still keeps every event after it, they go to the writer and
    /// the attach does not wait for a turn in flight. Otherwise the writer
    /// gets the transcript's tail, as `attach_writer` gives it. Errors if the
    /// session is not open.
    pub async fn subscribe(
        &self,
        session_id: &str,
        sender: impl Into<crate::bus::Writer>,
        from_seq: Option<u64>,
    ) -> Result<Subscription> {
        self.subscribe_as(session_id, sender, from_seq, ClientKind::default())
            .await
    }

    /// [`Engine::subscribe`] for `client`.
    pub async fn subscribe_as(
        &self,
        session_id: &str,
        sender: impl Into<crate::bus::Writer>,
        from_seq: Option<u64>,
        client: impl Into<AttachClient>,
    ) -> Result<Subscription> {
        let sender = sender.into();
        let client = client.into();
        self.wait_closed(session_id).await;
        let bus = self
            .get_bus(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        if let Some(from) = from_seq {
            let ((handle, replayed), mark) = self.plugin_payloads.attach(session_id, || {
                bus.attach_after_as(sender.clone(), Some(from), client.clone())
            });
            if replayed {
                bus.announce_attached(handle.client_id);
                return Ok(Subscription {
                    handle: AttachHandle {
                        payload_mark: mark,
                        ..handle
                    },
                    replayed: true,
                    transcript: TranscriptTail::default(),
                    last_seq: bus.last_seq(),
                });
            }
            bus.detach(handle.client_id);
        }
        let (handle, transcript) = self.attach_writer_as(session_id, sender, client).await?;
        Ok(Subscription {
            handle,
            replayed: false,
            transcript,
            last_seq: bus.last_seq(),
        })
    }

    /// Observe a LIVE descendant, never a persisted parent id or roster row.
    /// Registration holds both registry reads through the bus handoff so child
    /// disposal cannot clear the bus and then acquire a late observer.
    pub async fn watch_child(
        &self,
        parent: &str,
        owner: u64,
        child: &str,
        writer: impl Into<crate::bus::Writer>,
    ) -> Result<(std::sync::Arc<crate::bus::SessionBus>, u64, usize)> {
        self.sessions
            .watch_child(parent, owner, child, writer.into())
            .await
    }

    /// What a view of the finished descendant `child` of `parent` shows, from
    /// inside the parent's attachment: the newest messages of its saved
    /// transcript, as `MessageAdded` events, and how many come before them,
    /// which `LoadTranscript` pages in under the same authority
    /// ([`Engine::may_read_descendant`]). A live child is watched instead
    /// ([`Engine::watch_child`]).
    pub async fn finished_child_view(
        &self,
        parent: &str,
        owner: u64,
        child: &str,
    ) -> Result<(Vec<rb_ipc::ServerEvent>, usize)> {
        if self.get_runtime(child).await.is_some() {
            anyhow::bail!("child is live: watch it");
        }
        let record = self.descendant_record(parent, owner, child).await?;
        let tail = TranscriptTail::of(&record.messages);
        Ok((
            tail.messages
                .into_iter()
                .map(|message| rb_ipc::ServerEvent::MessageAdded { message })
                .collect(),
            tail.earlier,
        ))
    }

    /// Whether the client `owner` of `parent`'s input may read `child`'s
    /// transcript: the child's saved lineage leads to `parent`.
    pub async fn may_read_descendant(&self, parent: &str, owner: u64, child: &str) -> bool {
        self.descendant_record(parent, owner, child).await.is_ok()
    }

    /// `child`'s saved record, when the client `owner` owns `parent`'s input
    /// and the child's saved lineage leads to `parent`.
    async fn descendant_record(
        &self,
        parent: &str,
        owner: u64,
        child: &str,
    ) -> Result<rb_agent::session::SessionRecord> {
        let bus = self
            .get_bus(parent)
            .await
            .ok_or_else(|| anyhow!("parent is not live"))?;
        if !bus.is_input_owner(owner) {
            anyhow::bail!("parent input ownership required");
        }
        self.saved_descendant(parent, child).await
    }

    /// Check persisted lineage for both the watch and the model's transcript
    /// tool. A session ID alone never grants access to another tree.
    pub(crate) async fn saved_descendant(
        &self,
        parent: &str,
        child: &str,
    ) -> Result<rb_agent::session::SessionRecord> {
        anyhow::ensure!(parent != child, "not a descendant of parent");
        let record = self.store.peek(child).await?;
        let mut up = record.parent_id.clone();
        let mut hops = 0;
        loop {
            match up {
                Some(id) if id == parent => return Ok(record),
                Some(id) if hops < MAX_LINEAGE => {
                    hops += 1;
                    up = self.store.peek(&id).await?.parent_id;
                }
                _ => anyhow::bail!("not a descendant of parent"),
            }
        }
    }

    /// Wait until a close of `session_id` in progress, if any, is over: an
    /// open, an attach or a status that came during it then finds the
    /// session closed, not half torn down.
    pub async fn wait_closed(&self, session_id: &str) {
        self.sessions.closed(session_id).await;
    }

    /// Hold live lineage and ownership authority through a scoped delivery.
    /// A closed observer channel may drain events issued before child disposal,
    /// but never after the parent or one of a live child's ancestors is revoked.
    pub async fn with_child_observation_authority(
        &self,
        parent: &str,
        owner: u64,
        child: &str,
        child_bus: &SessionBus,
        deliver: impl FnOnce(),
    ) -> bool {
        self.sessions
            .with_child_observation_authority(parent, owner, child, child_bus, deliver)
            .await
    }

    /// Take client `client_id` off the session's bus, and nothing more: the
    /// session stays whoever is left. True when it was the last thing that
    /// held the session. A client that leaves goes through
    /// [`Engine::release_client`] instead.
    pub async fn detach_writer(&self, session_id: &str, client_id: u64) -> bool {
        match self.get_bus(session_id).await {
            Some(bus) => bus.detach(client_id),
            None => false,
        }
    }

    /// Hold the session open for a connection that asked to close it when it
    /// ends, attached or not. The connection is listed as the client
    /// `client`, and told through `writer` if another client detaches it.
    /// `None` when the session is not live. [`Engine::release_client`] with
    /// the id lets go.
    pub async fn hold_session(
        &self,
        session_id: &str,
        client: impl Into<AttachClient>,
        writer: impl Into<crate::bus::Writer>,
    ) -> Option<u64> {
        Some(
            self.get_bus(session_id)
                .await?
                .hold_for_owner(client, writer.into()),
        )
    }

    /// Whether `client_id` still holds the session: a hold another client
    /// released does not, and its connection no longer closes the session.
    pub async fn holds_session(&self, session_id: &str, client_id: u64) -> bool {
        match self.get_bus(session_id).await {
            Some(bus) => bus.has_client(client_id),
            None => false,
        }
    }

    /// A client let go of the session: off its bus, and a top-level session
    /// nothing holds now ends with it, its turn, children, monitors, jobs,
    /// MCP servers and teams. Only the detach that takes the last holder
    /// away ends it: a session nobody ever held is left alone, and so is a
    /// child, which lives and dies with its parent.
    pub async fn release_client(&self, session_id: &str, client_id: u64) -> Release {
        let Some(bus) = self.get_bus(session_id).await else {
            return Release::Kept;
        };
        if !bus.leave(client_id) {
            return Release::Kept;
        }
        self.end_unheld(session_id, &bus).await
    }

    /// A client left without meaning to (the daemon cut it off for not
    /// reading), or on its way back (it execs itself after an update): off
    /// the bus, with a hold in its place that a later attach of the same
    /// process `pid` takes over ([`Engine::claim_return`]). Its input is kept for its instance a while. Returns the
    /// hold, for the caller to let go of with [`Engine::release_client`]
    /// once the client's process is gone. `None` when no hold is needed: a
    /// child, a session another client holds, or one that is not live. When
    /// no hold is taken on a top-level session, the client leaves as any
    /// client does and its input goes to the oldest interactive client left;
    /// with its pid unknown that may be another program's client.
    pub async fn hold_for_return(
        &self,
        session_id: &str,
        client_id: u64,
        instance: Option<String>,
        pid: Option<i32>,
    ) -> Option<u64> {
        let bus = self.get_bus(session_id).await?;
        // A client another one detached has nothing to wait for.
        if !bus.has_client(client_id) {
            return None;
        }
        let owned = bus.is_input_owner(client_id);
        // No hold is needed for a child, nor when the process coming back is
        // attached already (on a new connection) and holds it alone. Another
        // program that holds it too, a viewer, is no reason to skip the hold:
        // its leaving must not end the session while the process lives. With
        // no process known, another holder keeps it.
        let others_hold = bus.client_count() > 1;
        let skip = match pid {
            Some(pid) => others_hold && bus.clients_besides(Some(pid)) == 0,
            None => others_hold,
        };
        if bus.is_child() {
            bus.detach(client_id);
            return None;
        }
        if skip {
            // The same process holds the session on another connection: the
            // input this client owned goes to it, or it would wait for a
            // client that is already here.
            bus.leave(client_id);
            return None;
        }
        let hold = bus.hold_for_return(pid, Some(client_id));
        bus.detach(client_id);
        if owned && let Some(instance) = instance {
            bus.reserve_owner(instance, Instant::now() + crate::RECLAIM_WINDOW);
        }
        Some(hold)
    }

    /// A client of process `pid` is attached to `session_id` again: the
    /// holds kept for that process while it was away go.
    pub async fn claim_return(&self, session_id: &str, pid: Option<i32>) {
        if let (Some(pid), Some(bus)) = (pid, self.get_bus(session_id).await) {
            bus.take_return_holds(pid);
        }
    }

    /// End each of `session_ids` that nothing holds once `window` passed:
    /// the sessions a handoff carried over, whose owner did not come back
    /// for them. A child, and a session a client holds by then, stay.
    pub fn close_unclaimed_after(
        self: &Arc<Self>,
        session_ids: Vec<String>,
        window: Duration,
    ) -> tokio::task::JoinHandle<()> {
        // The wait holds no engine: it ends with nothing done when the engine
        // is gone or stopping by then, never keeping it alive to write.
        let engine = crate::engine_ref::WeakEngine::new(self);
        tokio::spawn(async move {
            if session_ids.is_empty() {
                return;
            }
            tokio::time::sleep(window).await;
            if let Some(engine) = engine.upgrade()
                && !engine.is_stopping()
            {
                engine.close_unclaimed(&session_ids).await;
            }
        })
    }

    /// Close each of `session_ids` that is live and that nothing holds.
    pub async fn close_unclaimed(&self, session_ids: &[String]) {
        for session_id in session_ids {
            if let Some(bus) = self.get_bus(session_id).await
                && bus.holder_count() == 0
            {
                tracing::info!(session_id, "closing a session nobody holds");
                self.end_unheld(session_id, &bus).await;
            }
        }
    }

    /// Wait until new work may start again: no swap drains and admission is
    /// open. A session whose last client left while a swap held admission
    /// closed ([`Release::Fenced`]) is closed then, if the swap rolled back.
    pub async fn wait_admission_open(&self) {
        self.lifecycle.wait_open().await;
    }

    /// The admission fence alone, for a task that waits on it without
    /// keeping the engine alive ([`Lifecycle::wait_open`]).
    pub fn admission(&self) -> Arc<crate::handoff::Lifecycle> {
        self.lifecycle.clone()
    }

    /// The daemon is stopping: its turns are being stopped for shutdown.
    /// Work a session's lifetime deferred is not started any more.
    pub fn is_stopping(&self) -> bool {
        self.lifecycle
            .boundary_stop
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Close `session_id`, whose bus is `bus`, when nothing holds it and it
    /// is no child.
    async fn end_unheld(&self, session_id: &str, bus: &Arc<SessionBus>) -> Release {
        if bus.is_child() {
            return Release::Kept;
        }
        // A daemon whose admission a handoff closed carries the session to
        // the next one, or closes it once a rollback reopens admission.
        if self.lifecycle.is_fenced() {
            return Release::Fenced;
        }
        // A client that attached meanwhile holds it, and a reopen keeps the
        // bus: the session to end is the one this bus is the bus of.
        let same = self
            .get_bus(session_id)
            .await
            .is_some_and(|live| Arc::ptr_eq(&live, bus));
        if !same || bus.holder_count() > 0 {
            return Release::Kept;
        }
        tracing::info!(session_id, "the last client left: closing the session");
        match self.close_session(session_id).await {
            Ok(_) => Release::Ended,
            Err(error) => {
                tracing::debug!(session_id, %error, "the session did not close");
                if self.lifecycle.is_fenced() {
                    Release::Fenced
                } else {
                    Release::Kept
                }
            }
        }
    }

    /// Sanity check used by the daemon before processing a `SendMessage`
    /// from a non-owner client. Read-only attaches are explicitly
    /// rejected so two TUIs can't accidentally race typing.
    pub async fn is_input_owner(&self, session_id: &str, client_id: u64) -> bool {
        match self.get_bus(session_id).await {
            Some(bus) => bus.is_input_owner(client_id),
            None => false,
        }
    }
}
