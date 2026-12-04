//! Attaching clients to a live session and observing its children.

use crate::bus::{AttachClient, AttachHandle, SessionBus};
use crate::session_ops::transcript::TranscriptTail;
use crate::{Engine, Subscription};
use anyhow::{Result, anyhow};
use rb_ipc::ClientKind;

impl Engine {
    /// Put a client on the session's bus with `attach`, and mark its handle
    /// with the plugin payloads the session had kept by then.
    fn attach_marked(
        &self,
        session_id: &str,
        attach: impl FnOnce() -> AttachHandle,
    ) -> AttachHandle {
        let (handle, mark) = self.plugin_payloads.attach(session_id, attach);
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
        let handle = self.attach_marked(session_id, || bus.attach_as(sender, client));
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
        let bus = self
            .get_bus(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let sender = sender.into();
        Ok(self.attach_marked(session_id, || bus.attach_as(sender, client)))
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
        let bus = self
            .get_bus(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        if let Some(from) = from_seq {
            let ((handle, replayed), mark) = self.plugin_payloads.attach(session_id, || {
                bus.attach_after_as(sender.clone(), Some(from), client.clone())
            });
            if replayed {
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
    ) -> Result<(std::sync::Arc<crate::bus::SessionBus>, u64)> {
        self.sessions
            .watch_child(parent, owner, child, writer.into())
            .await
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

    pub async fn detach_writer(&self, session_id: &str, client_id: u64) {
        if let Some(bus) = self.get_bus(session_id).await {
            bus.detach(client_id);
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
