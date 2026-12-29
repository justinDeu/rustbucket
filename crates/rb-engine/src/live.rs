//! Live sessions, their trees and their clients: what `ListLive`,
//! `ListClients`, `DetachClient` and `ResolveSession` answer, the daemon-wide
//! notices that a session became live or ended, and the daemon scripts'
//! `client.attached` and `client.detached`.

use crate::Engine;
use crate::bus::{RosterListener, SessionBus};
use crate::engine_ref::WeakEngine;
use anyhow::{Result, anyhow};
use rb_ipc::{ClientInfo, ClientRef, LiveChild, LiveSession, ServerEvent};
use rb_schema::hook::{ClientCtx, ClientRecord, DaemonEvent};
use std::sync::Arc;

/// How many saved parents a child's lineage is followed through.
const MAX_LINEAGE: usize = 32;

/// The daemon scripts' side of a bus's roster.
struct RosterHooks(WeakEngine);

impl RosterHooks {
    fn fire(&self, event: DaemonEvent, session_id: &str, client: &ClientInfo) {
        if let Some(engine) = self.0.upgrade() {
            engine.fire_daemon(
                event,
                &ClientCtx {
                    session_id: session_id.to_string(),
                    client: ClientRecord {
                        id: client.id,
                        kind: match client.kind {
                            rb_ipc::ClientKind::Tui => "tui",
                            rb_ipc::ClientKind::Headless => "headless",
                            rb_ipc::ClientKind::Client => "client",
                        }
                        .to_string(),
                        name: client.name.clone(),
                        pid: client.pid,
                        instance: client.instance.clone(),
                        attached_at: client.attached_at,
                        owns_input: client.owns_input,
                        focus: client.focus.clone(),
                    },
                },
            );
        }
    }
}

impl RosterListener for RosterHooks {
    fn attached(&self, session_id: &str, client: &ClientInfo) {
        self.fire(DaemonEvent::ClientAttached, session_id, client);
    }

    fn detached(&self, session_id: &str, client: &ClientInfo) {
        if let Some(engine) = self.0.upgrade() {
            engine.peers.detached(session_id, client.id);
        }
        self.fire(DaemonEvent::ClientDetached, session_id, client);
    }
}

impl Engine {
    /// What a top-level session's bus tells the daemon's scripts when a
    /// client joins or leaves.
    pub(crate) fn roster_listener(self: &Arc<Self>) -> Arc<dyn RosterListener> {
        Arc::new(RosterHooks(WeakEngine::new(self)))
    }

    /// The live top-level sessions, oldest first, each with its tree and its
    /// clients. `directory` keeps the ones that run there.
    pub async fn live_sessions(&self, directory: Option<&str>) -> Vec<LiveSession> {
        let buses: Vec<(String, Arc<SessionBus>)> = self
            .sessions
            .buses()
            .await
            .iter()
            .filter(|(_, bus)| !bus.is_child())
            .map(|(id, bus)| (id.clone(), bus.clone()))
            .collect();
        let directory = directory.map(rb_agent::session::layout::canonical_dir);
        let mut sessions = Vec::new();
        for (id, bus) in buses {
            // A session that is closing has no runtime left to ask.
            let Some(runtime) = self.get_runtime(&id).await else {
                continue;
            };
            let (created_at, title, recorded_dir) = self.live_facts(&id).await;
            let working_dir = runtime.working_dir.clone().or(recorded_dir);
            if let Some(wanted) = &directory
                && working_dir.as_deref().map(|dir| dir.trim_end_matches('/'))
                    != Some(wanted.trim_end_matches('/'))
            {
                continue;
            }
            let mode = self
                .permission_mode_snapshot(&id)
                .await
                .map(|(mode, _)| mode)
                .unwrap_or_default();
            sessions.push((
                created_at,
                LiveSession {
                    title,
                    working_dir,
                    mode,
                    turn: self.turn_in_progress(&id).await,
                    work: self.session_work(&id).await,
                    clients: bus.client_infos(),
                    children: LiveChild::tree(&id, &self.list_runs(&id).await),
                    id,
                },
            ));
        }
        sessions.sort_by(|a, b| (a.0, &a.1.id).cmp(&(b.0, &b.1.id)));
        sessions.into_iter().map(|(_, session)| session).collect()
    }

    /// When the live session `id` began, what to call it and where it runs, read from what
    /// the engine holds: the index's entry in memory, else the record when
    /// no turn holds it. Never the sessions directory, so a client that
    /// lists on every `SessionLive` costs no scan.
    async fn live_facts(&self, id: &str) -> (u64, String, Option<String>) {
        if let Some(entry) = self.store.cached_entry(id) {
            return (
                entry.created_at,
                entry.display_title(),
                entry.working_dir.clone(),
            );
        }
        if let Some(handle) = self.get_session(id).await
            && let Ok(record) = handle.try_lock()
        {
            let first = rb_agent::session::text::derive_first_prompt(
                &record.messages,
                rb_agent::session::text::FIRST_PROMPT_MAX,
            )
            .unwrap_or_default();
            return (
                record.created_at,
                rb_agent::session::text::title_or_prompt(record.title.as_ref(), &first),
                record.working_dir.clone(),
            );
        }
        (u64::MAX, "(untitled)".to_string(), None)
    }

    /// The clients attached to the live top-level session `session_id`, and
    /// the holds kept for clients coming back.
    pub async fn session_client_list(&self, session_id: &str) -> Result<Vec<ClientInfo>> {
        let bus = self.live_top_level(session_id).await?;
        Ok(bus.client_infos())
    }

    /// Run `f` on the clients of `session_id` with the roster held still: a
    /// change to it is told to the clients under the same lock. What `f`
    /// queues for a client therefore never goes back in time. `None` when
    /// the session is not live. `f` must not call the engine or the bus.
    pub async fn with_client_roster<R>(
        &self,
        session_id: &str,
        f: impl FnOnce(Vec<ClientInfo>) -> R,
    ) -> Option<R> {
        let bus = self
            .get_bus(session_id)
            .await
            .filter(|bus| !bus.is_child())?;
        Some(bus.with_roster(f))
    }

    /// Say to client `client_id` of `session_id` that `by` detached it, and
    /// return its record. The caller lets go of it next
    /// ([`Engine::release_client`]). A hold kept for a client coming back has
    /// no connection to tell. Errors when the session is not live or has no
    /// such client.
    pub async fn tell_detached(
        &self,
        session_id: &str,
        client_id: u64,
        by: ClientRef,
    ) -> Result<ClientInfo> {
        let bus = self.live_top_level(session_id).await?;
        let info = bus
            .client_info(client_id)
            .ok_or_else(|| anyhow!("session {session_id} has no client {client_id}"))?;
        // A hold kept for a client that went away has no connection to tell.
        if !info.return_hold {
            bus.send_to(
                client_id,
                ServerEvent::Detached {
                    session_id: session_id.to_string(),
                    by,
                },
            );
        }
        Ok(info)
    }

    async fn live_top_level(&self, session_id: &str) -> Result<Arc<SessionBus>> {
        self.wait_closed(session_id).await;
        self.get_bus(session_id)
            .await
            .filter(|bus| !bus.is_child())
            .ok_or_else(|| anyhow!("no live session: {session_id}"))
    }

    /// The live top-level session `id` belongs to, and `id` again when it
    /// names a child agent of it, running or finished. Errors when `id` is
    /// no live session and no child of one.
    pub async fn resolve_session(&self, id: &str) -> Result<(String, Option<String>)> {
        self.wait_closed(id).await;
        if let Some(bus) = self.get_bus(id).await
            && !bus.is_child()
        {
            return Ok((id.to_string(), None));
        }
        // A live child knows its ancestors, the top-level session last.
        if let Some(runtime) = self.get_runtime(id).await
            && let Some(root) = runtime.ancestor_ids.last()
        {
            return Ok((root.clone(), Some(id.to_string())));
        }
        // A finished child is known by its saved lineage.
        let mut up = self.store.peek(id).await.ok().and_then(|r| r.parent_id);
        for _ in 0..MAX_LINEAGE {
            let Some(parent) = up else { break };
            if let Some(bus) = self.get_bus(&parent).await
                && !bus.is_child()
            {
                return Ok((parent, Some(id.to_string())));
            }
            up = self
                .store
                .peek(&parent)
                .await
                .ok()
                .and_then(|r| r.parent_id);
        }
        Err(anyhow!("no live session: {id}"))
    }

    /// Tell every client of every other top-level session that `session_id`
    /// became live.
    pub(crate) async fn announce_session_live(&self, session_id: &str) {
        self.tell_every_session(
            ServerEvent::SessionLive {
                session_id: session_id.to_string(),
            },
            Some(session_id),
        )
        .await;
    }

    /// Tell every client of every top-level session that `session_id` ended.
    /// Its own bus is gone by then.
    pub(crate) async fn announce_session_ended(&self, session_id: &str) {
        self.tell_every_session(
            ServerEvent::SessionEnded {
                session_id: session_id.to_string(),
            },
            Some(session_id),
        )
        .await;
    }

    /// Send `event` to the clients of every top-level session but `except`:
    /// the way the daemon tells every client something, as the swap and the
    /// update notices do.
    async fn tell_every_session(&self, event: ServerEvent, except: Option<&str>) {
        let buses: Vec<Arc<SessionBus>> = self
            .sessions
            .buses()
            .await
            .iter()
            .filter(|(id, bus)| !bus.is_child() && Some(id.as_str()) != except)
            .map(|(_, bus)| bus.clone())
            .collect();
        for bus in buses {
            bus.send(event.clone());
        }
    }
}
