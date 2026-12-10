//! Attaching a connection to a session, detaching it, and who owns the
//! session's input.

use crate::*;

/// Observation is recoverable: overflow ends this watch and the client may
/// resubscribe without cutting the connection that owns the parent.
pub(crate) const CHILD_OBSERVATION_RELAY_LIMIT: usize = 4096;

#[cfg(test)]
pub(crate) const CHILD_OBSERVATION_RELAY_TEST_ID: &str = "__bounded-relay-test__";
#[cfg(test)]
static CHILD_OBSERVATION_RELAY_TEST_GATE: std::sync::OnceLock<(
    tokio::sync::Notify,
    tokio::sync::Notify,
)> = std::sync::OnceLock::new();

#[cfg(test)]
pub(crate) fn child_observation_relay_test_gate()
-> &'static (tokio::sync::Notify, tokio::sync::Notify) {
    CHILD_OBSERVATION_RELAY_TEST_GATE.get_or_init(Default::default)
}

/// A client's view of a child agent, from inside its attachment to the
/// parent: while it stands, the child is the client's focus.
pub(crate) struct ChildWatch {
    parent: String,
    /// The parent's bus, and this connection's client on it.
    parent_bus: Arc<rb_engine::bus::SessionBus>,
    owner: u64,
    child: String,
    /// The watch of a running child. None for a finished child's view, and
    /// once the child ended: the view stays until the client leaves it.
    live: Option<LiveWatch>,
    cancel: CancellationToken,
}

/// The observer a running child's bus holds for a view.
struct LiveWatch {
    bus: Arc<rb_engine::bus::SessionBus>,
    id: u64,
}

impl Drop for LiveWatch {
    fn drop(&mut self) {
        self.bus.unobserve(self.id);
    }
}

impl Drop for ChildWatch {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.parent_bus.clear_focus_of(self.owner, &self.child);
    }
}

pub(crate) async fn handle_watch_child(
    app: &SharedApp,
    reply: ReplyTo,
    attachments: &Arc<Mutex<Attachments>>,
    observer_id: String,
    parent_session_id: String,
    child_session_id: String,
) {
    let asked = child_session_id;
    let rejection = |reason: String| ServerEvent::ChildObservationRejected {
        observer_id: observer_id.clone(),
        parent_session_id: parent_session_id.clone(),
        child_session_id: asked.clone(),
        reason,
    };
    // `@alias` and `@a/b` name a child of the session's tree.
    let child_session_id = if asked.starts_with('@') {
        let tree =
            rb_ipc::LiveChild::tree(&parent_session_id, &app.list_runs(&parent_session_id).await);
        match rb_ipc::resolve_child(&tree, &asked) {
            Ok(child) => child.id.clone(),
            Err(error) => return reply.event(rejection(error.to_string())),
        }
    } else {
        asked.clone()
    };
    let mut state = attachments.lock().await;
    if state.closed || state.observations.contains_key(&observer_id) {
        return reply.event(rejection(
            "closed connection or duplicate observer id".into(),
        ));
    }
    let Some(owner) = state.by_session.get(&parent_session_id).copied() else {
        return reply.event(rejection("attach to parent first".into()));
    };
    let Some(parent_bus) = app.get_bus(&parent_session_id).await else {
        return reply.event(rejection("attach to parent first".into()));
    };
    let (tx, mut rx) = rb_engine::bus::Writer::channel(CHILD_OBSERVATION_RELAY_LIMIT);
    let (bus, id) = match app
        .watch_child(&parent_session_id, owner, &child_session_id, tx)
        .await
    {
        Ok(watch) => watch,
        Err(error) => {
            drop(state);
            // A child that finished is viewed from its saved transcript, in
            // the parent's attachment like a live one: the view opens and
            // ends at once, and nothing of it needs undoing.
            return match app
                .finished_child_view(&parent_session_id, owner, &child_session_id)
                .await
            {
                Ok((events, earlier)) => {
                    let conn = reply.conn().clone();
                    // The view has no watch to keep, but it is where the
                    // client looks until it leaves it.
                    {
                        let mut state = attachments.lock().await;
                        if !state.closed && !state.observations.contains_key(&observer_id) {
                            state.observations.insert(
                                observer_id.clone(),
                                ChildWatch {
                                    parent: parent_session_id.clone(),
                                    parent_bus: parent_bus.clone(),
                                    owner,
                                    child: child_session_id.clone(),
                                    live: None,
                                    cancel: CancellationToken::new(),
                                },
                            );
                            parent_bus.set_focus(owner, Some(child_session_id.clone()));
                        }
                    }
                    reply.send(Vec::new());
                    push(
                        &conn,
                        ServerEvent::ChildObservation {
                            observer_id,
                            parent_session_id,
                            child_session_id,
                            snapshot: true,
                            events,
                            ended: true,
                            earlier,
                        },
                    );
                }
                Err(_) => reply.event(rejection(error.to_string())),
            };
        }
    };
    let observed_bus = bus.clone();
    let cancel = CancellationToken::new();
    state.observations.insert(
        observer_id.clone(),
        ChildWatch {
            parent: parent_session_id.clone(),
            parent_bus: parent_bus.clone(),
            owner,
            child: child_session_id.clone(),
            live: Some(LiveWatch { bus, id }),
            cancel: cancel.clone(),
        },
    );
    parent_bus.set_focus(owner, Some(child_session_id.clone()));
    drop(state);
    let conn = reply.conn().clone();
    // The empty reply acknowledges admission; the first scoped push is always
    // the snapshot queued atomically by the bus ahead of all live events.
    reply.send(Vec::new());
    let app = app.clone();
    let attachments = attachments.clone();
    tokio::spawn(async move {
        #[cfg(test)]
        if observer_id == CHILD_OBSERVATION_RELAY_TEST_ID {
            let (entered, release) = child_observation_relay_test_gate();
            entered.notify_one();
            release.notified().await;
        }
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(25));
        loop {
            let message = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                message = rx.recv() => Some(message),
                _ = tick.tick() => None,
            };
            // Recheck before every delivery, and even when the child is quiet.
            let attached = {
                let state = attachments.lock().await;
                !state.closed && state.by_session.get(&parent_session_id) == Some(&owner)
            };
            let authorized = attached && app.is_input_owner(&parent_session_id, owner).await;
            // Lineage authority is held by the bus registration: disposal
            // closes its sender. Drain already-issued final events before EOF.
            let lineage = app
                .live_mode_ancestors(&child_session_id)
                .await
                .iter()
                .any(|id| id == &parent_session_id);
            // A disposed child's closed bus may still have its final messages
            // queued. A live bus whose lineage was revoked may not send more.
            let revoked = !lineage && !rx.is_closed();
            if !authorized || revoked || matches!(message, Some(None)) {
                break;
            }
            if let Some(Some(message)) = message {
                let snapshot = matches!(message.as_ref(), ServerMessage::Reply { .. });
                let event = ServerEvent::ChildObservation {
                    observer_id: observer_id.clone(),
                    parent_session_id: parent_session_id.clone(),
                    child_session_id: child_session_id.clone(),
                    snapshot,
                    events: message.to_server_events(),
                    ended: false,
                    earlier: 0,
                };
                let state = attachments.lock().await;
                if state.closed
                    || cancel.is_cancelled()
                    || state.by_session.get(&parent_session_id) != Some(&owner)
                    || !app
                        .with_child_observation_authority(
                            &parent_session_id,
                            owner,
                            &child_session_id,
                            &observed_bus,
                            || push(&conn, event),
                        )
                        .await
                {
                    break;
                }
            }
        }
        let mut state = attachments.lock().await;
        if !cancel.is_cancelled() {
            // The child ended: its view stays, with the client's focus on
            // it, until the client leaves it.
            if let Some(watch) = state.observations.get_mut(&observer_id) {
                watch.live = None;
            }
            push(
                &conn,
                ServerEvent::ChildObservation {
                    observer_id,
                    parent_session_id,
                    child_session_id,
                    snapshot: false,
                    events: vec![],
                    ended: true,
                    earlier: 0,
                },
            );
        }
    });
}

/// Let go of `session_id` for client `client_id`, ending the session when
/// it was the last holder. One whose last holder left while a swap holds
/// admission closed goes to the next daemon, or, when the swap rolls back
/// and reopens this one, ends then if nobody holds it.
pub(crate) async fn release(app: &SharedApp, session_id: &str, client_id: u64) {
    if app.release_client(session_id, client_id).await == rb_engine::Release::Fenced {
        let session_id = session_id.to_string();
        after_admission_opens(app, move |app| async move {
            app.close_unclaimed(&[session_id]).await;
        });
    }
}

/// Close a session a connection that ended owned
/// (`CloseSessionOnDisconnect`). A close a swap's fence refused runs once
/// admission reopens, if the swap rolled back and the session is still live.
pub(crate) async fn close_owned(app: &SharedApp, session_id: String) {
    if let Err(error) = app.close_session(&session_id).await {
        tracing::debug!(session_id, %error, "the owned session did not close now");
        after_admission_opens(app, move |app| async move {
            if app.get_bus(&session_id).await.is_some()
                && let Err(error) = app.close_session(&session_id).await
            {
                tracing::debug!(session_id, %error, "the owned session did not close");
            }
        });
    }
}

/// Run `work` once a swap's fence opens again: a rollback. The wait holds the
/// fence alone, not the engine, so it never keeps the engine alive; `work`
/// runs only on an engine that is still there and not stopping. After a
/// handoff that went ahead the fence never opens, and the wait ends with
/// the daemon.
fn after_admission_opens<F, Fut>(app: &SharedApp, work: F)
where
    F: FnOnce(SharedApp) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let admission = app.admission();
    let engine = Arc::downgrade(app);
    drop(tokio::spawn(async move {
        admission.wait_open().await;
        if let Some(app) = engine.upgrade()
            && !app.is_stopping()
        {
            work(app).await;
        }
    }));
}

/// Attach this connection to a live session. Runs on its own task: the
/// transcript snapshot waits for the session lock, which a turn in flight
/// holds until it ends or pauses for approval. With `subscribe` (the
/// `Subscribe` request) the connection picks the stream up after the `seq`
/// it names, and a session that still keeps those events does not wait.
pub(crate) async fn handle_attach(
    app: &SharedApp,
    reply: ReplyTo,
    attachments: &Arc<Mutex<Attachments>>,
    session_id: String,
    subscribe: Option<Option<u64>>,
) {
    let rejection = |reason: String| ServerEvent::AttachRejected {
        session_id: session_id.clone(),
        reason,
    };
    if attached_here(app, attachments, &session_id).await {
        reply.event(rejection("already attached on this connection".to_string()));
        return;
    }

    // Attach is for a session that runs: one that does not is resumed. One
    // that is closing is not, once it closed.
    app.wait_closed(&session_id).await;
    if app.get_bus(&session_id).await.is_none() {
        reply.event(rejection(not_live(&session_id)));
        return;
    }
    let conn = reply.conn().clone();
    let client = attachments.lock().await.attach_client();
    let attached = match subscribe {
        Some(from_seq) => {
            app.subscribe_as(&session_id, conn.clone(), from_seq, client)
                .await
        }
        None => app
            .attach_writer_as(&session_id, conn.clone(), client)
            .await
            .map(|(handle, transcript)| rb_engine::Subscription {
                handle,
                replayed: false,
                transcript,
                last_seq: 0,
            }),
    };
    let subscription = match attached {
        Ok(subscription) => subscription,
        Err(e) => {
            reply.event(rejection(e.to_string()));
            return;
        }
    };
    let handle = subscription.handle;
    // Requests are no longer handled one at a time, so the check above can
    // lose a race against a second attach, and the connection may have
    // closed while this one waited. Settle both under the lock that records
    // the attachment.
    let refusal = {
        let mut attachments = attachments.lock().await;
        if attachments.closed {
            Some("connection closed")
        } else if attached_here_in(app, &attachments, &session_id).await {
            Some("already attached on this connection")
        } else {
            attachments
                .by_session
                .insert(session_id.clone(), handle.client_id);
            None
        }
    };
    if let Some(reason) = refusal {
        // A connection that closed meanwhile left: the session goes with it
        // if it was the last to hold it. A second attach of this connection
        // holds it still.
        release(app, &session_id, handle.client_id).await;
        reply.event(rejection(reason.to_string()));
        return;
    }
    // Recorded: a hold kept for this client's process while it was away
    // goes, now that it holds the session itself. An attach refused above
    // never takes it.
    let peer = attachments.lock().await.peer;
    app.claim_return(&session_id, peer).await;
    let (provider, model) = app.session_selection(&session_id).await;
    let reasoning_effort = app.session_reasoning_effort(&session_id).await;
    let plugins = app.session_plugin_infos(&session_id).await;
    let project = app.session_project_config(&session_id).await;
    let jobs = app.job_snapshot(&session_id);
    let status = app.status_snapshot(&session_id).await;
    let (permission_mode, mode_stamp) = app
        .permission_mode_snapshot(&session_id)
        .await
        .map(|(mode, stamp)| (Some(mode), Some(stamp)))
        .unwrap_or_default();
    let replayed = subscription.replayed;
    let accepted = match subscribe {
        Some(_) => ServerEvent::Subscribed {
            permission_mode,
            mode_stamp,
            session_id: session_id.clone(),
            is_input_owner: handle.is_input_owner,
            provider: Some(provider),
            model: Some(model),
            reasoning_effort,
            replayed: subscription.replayed,
            transcript: subscription.transcript.messages,
            earlier: subscription.transcript.earlier,
            last_seq: subscription.last_seq,
            plugins,
            project,
        },
        None => ServerEvent::AttachAccepted {
            permission_mode,
            mode_stamp,
            session_id: session_id.clone(),
            transcript: subscription.transcript.messages,
            earlier: subscription.transcript.earlier,
            is_input_owner: handle.is_input_owner,
            provider: Some(provider),
            model: Some(model),
            reasoning_effort,
            plugins,
            project,
        },
    };
    let mut events = vec![accepted];
    // The client starts from the status the session has now, whatever
    // events of the stream it also gets.
    if let Some(status) = status {
        events.push(ServerEvent::StatusChanged { status });
    }
    // A client that did not see the stream that asked for them is shown the
    // approvals MCP clients wait on, or no one could answer a call that
    // waits for an attached client.
    if !replayed && let Some(approvals) = app.served_approvals_event(&session_id).await {
        events.push(approvals);
    }
    // The questions waiting for the session's clients are no part of the
    // stream either: a client that restarted is shown them again.
    events.extend(app.question_events(&session_id));
    // And from the messages waiting for a turn, which no stream replays.
    events.push(ServerEvent::InputQueue {
        session_id: session_id.clone(),
        items: app.queued_inputs(&session_id),
    });
    // A client that attaches to a session with background jobs starts from
    // the jobs it has now, not from none.
    if !jobs.is_empty() {
        events.push(ServerEvent::JobList {
            session_id: session_id.clone(),
            jobs,
        });
    }
    events.push(ServerEvent::RunList {
        runs: app.list_runs(&session_id).await,
    });
    // How the last daemon swap ended for this session, so a client that
    // reconnected after it, a fresh UI included, can finish drawing it.
    if let Some(event) = app.swap_outcome(&session_id) {
        events.push(ServerEvent::DaemonSwap { event });
    }
    if let Some(event) = app.update_notice() {
        events.push(ServerEvent::Update { event });
    }
    reply.send(events);
    push_client_list(app, &conn, &session_id, handle.client_id).await;
    // What the session's plugins sent their UI halves before this client
    // came, so a TUI that starts later shows it at once. After the reply:
    // the client takes the attach as the start of a session's state.
    app.send_plugin_payloads(&session_id, &handle, |event| push(&conn, event));
}

/// Whether this connection is attached to `session_id` now. Another client
/// may have detached it (`DetachClient`), which leaves its record here until
/// the connection next lets go: that record is no attachment.
async fn attached_here(
    app: &SharedApp,
    attachments: &Arc<Mutex<Attachments>>,
    session_id: &str,
) -> bool {
    let state = attachments.lock().await;
    attached_here_in(app, &state, session_id).await
}

async fn attached_here_in(app: &SharedApp, state: &Attachments, session_id: &str) -> bool {
    let Some(client_id) = state.by_session.get(session_id).copied() else {
        return false;
    };
    app.get_bus(session_id)
        .await
        .is_some_and(|bus| bus.has_client(client_id))
}

/// Tell a client that attached the clients of the session. The list is
/// taken, and queued, with the roster held still, so a client that joins or
/// leaves meanwhile is in the list or told after it, never lost between.
pub(crate) async fn push_client_list(app: &SharedApp, conn: &ConnTx, session_id: &str, you: u64) {
    app.with_client_roster(session_id, |clients| {
        push(
            conn,
            ServerEvent::ClientList {
                session_id: session_id.to_string(),
                clients,
                you: Some(you),
            },
        );
    })
    .await;
}

pub(crate) async fn handle_detach(
    app: &SharedApp,
    reply: ReplyTo,
    attachments: &Arc<Mutex<Attachments>>,
    session_id: String,
) {
    let client_id = {
        let mut state = attachments.lock().await;
        state
            .observations
            .retain(|_, watch| watch.parent != session_id);
        state.by_session.remove(&session_id)
    };
    if let Some(id) = client_id {
        // A session this client was the last to hold has ended when the
        // answer comes.
        release(app, &session_id, id).await;
        reply.event(ServerEvent::DetachAcknowledged { session_id });
    } else {
        reply.error(format!("not attached to session {session_id}"));
    }
}

/// Validate that a client-initiated turn may start for `session_id`, running
/// the guards shared by `start_client_turn` and `begin_batch_approval`:
///
/// 1. **Ownership** — the connection must be the input owner of the session.
///    Read-only attaches are rejected so two TUIs can never race typing (or,
///    for a batch approval, so a read-only connection can't drive another
///    client's session).
/// 2. **Live session** — the session must have a live event bus.
///
/// The single-turn guard is enforced separately by the atomic
/// `TurnRunner::claim` in the callers, so it cannot race a monitor wake
/// claiming the same slot (issue #94).
///
/// On success returns the session's event bus (streamed events go through it
/// so every attached client sees them). On any failure it returns the
/// `Error` the request is answered with.
pub(crate) async fn validate_turn_context(
    app: &SharedApp,
    attachments: &Arc<Mutex<Attachments>>,
    session_id: &str,
) -> Result<Arc<rb_engine::bus::SessionBus>, ServerEvent> {
    let my_client_id = attachments.lock().await.by_session.get(session_id).copied();
    let is_owner = match my_client_id {
        Some(cid) => app.is_input_owner(session_id, cid).await,
        None => false,
    };
    if !is_owner {
        return Err(ServerEvent::Error {
            message: not_owner(session_id).message,
            code: Some(rb_ipc::ErrorCode::NotOwner),
        });
    }

    app.get_bus(session_id)
        .await
        .ok_or_else(|| ServerEvent::Error {
            message: format!("no live session: {session_id}"),
            code: None,
        })
}

/// Start a client-initiated turn (typed message, skill invocation,
/// compaction): ownership check, then the engine's turn lifecycle from the
/// single-turn guard on. The request is answered once the turn has its
/// slot, and the turn reports on the session's stream.
pub(crate) async fn start_client_turn(
    app: &SharedApp,
    reply: ReplyTo,
    attachments: &Arc<Mutex<Attachments>>,
    session_id: String,
    work: TurnWork,
) {
    let bus = match validate_turn_context(app, attachments, &session_id).await {
        Ok(bus) => bus,
        Err(refusal) => return reply.event(refusal),
    };
    // Claim the session's turn slot atomically before any turn setup, so a
    // cancel arriving immediately can't miss the token and a monitor wake
    // can't claim the same slot in a check/insert gap.
    let runner = TurnRunner::new(app.clone());
    let Some(cancel) = runner.claim(&session_id).await else {
        return reply.event(turn_in_progress());
    };
    reply.send(Vec::new());
    runner.run(session_id, bus, cancel, work).await;
}

/// Run a command of the session for its owner. The command holds the turn
/// slot while it runs, so a message typed meanwhile waits and `CancelTurn`
/// stops it. A command that asks for a turn runs it in the same slot. One
/// that does not frees the slot, and what waited for it goes on.
pub(crate) async fn run_command(
    app: &SharedApp,
    reply: ReplyTo,
    attachments: &Arc<Mutex<Attachments>>,
    session_id: String,
    name: String,
    args: String,
    origin: rb_ipc::CommandOrigin,
) {
    let bus = match validate_turn_context(app, attachments, &session_id).await {
        Ok(bus) => bus,
        Err(refusal) => return reply.event(refusal),
    };
    let runner = TurnRunner::new(app.clone());
    let Some(cancel) = runner.claim(&session_id).await else {
        return reply.event(turn_in_progress());
    };
    // What the reply says, so the client that ran the command learns it is
    // over: the slot is free again, or a turn runs in it.
    let done = |turn: bool| ServerEvent::CommandDone {
        session_id: session_id.clone(),
        command: name.clone(),
        turn,
    };
    match app
        .run_command(&session_id, &name, &args, origin, &bus, &cancel)
        .await
    {
        Ok(rb_engine::CommandEnd::Turn(work)) => {
            reply.event(done(true));
            runner.run(session_id, bus, cancel, work).await;
        }
        Ok(rb_engine::CommandEnd::Done) => {
            bus.discard_turn();
            runner.release(&session_id).await;
            reply.event(done(false));
        }
        Err(e) => {
            // A cancelled command leaves its `TurnCancelled` in the stream's
            // turn, and the next turn's result would say it was cancelled.
            bus.discard_turn();
            runner.release(&session_id).await;
            reply.error(format!("{e:#}"));
        }
    }
}

/// Why an attach to a session that does not run is refused, and what to
/// do instead.
fn not_live(session_id: &str) -> String {
    format!(
        "no live session: {session_id}. It is not open in the daemon; resume it with \
         `rustbucket --resume {session_id}`"
    )
}

fn turn_in_progress() -> ServerEvent {
    ServerEvent::Error {
        message: rb_ipc::TURN_IN_PROGRESS.to_string(),
        code: None,
    }
}

/// What `begin_batch_approval` hands to the continuation: the session's bus,
/// the claimed turn slot's token, and the held auto-allow calls taken from
/// the stash.
pub(crate) struct ApprovalTurn {
    pub(crate) bus: Arc<rb_engine::bus::SessionBus>,
    pub(crate) cancel: CancellationToken,
    pub(crate) held: Vec<rb_engine::HeldCall>,
}

/// First half of a batch approval, cheap enough to run inline in the
/// connection loop. Mirrors `start_client_turn`'s guards: a batch approval
/// resumes the agent loop just like a user turn, so only the input-owning
/// connection may submit one, the session must be live, and no other turn
/// may be in flight (else the approval would overwrite the active cancel
/// token and spawn a second agent loop over the same transcript, corrupting
/// it).
///
/// On success the turn slot is claimed atomically, so a concurrent turn or
/// monitor wake cannot start a second loop and a cancel that arrives next
/// finds the token. On failure it returns the `Error` the request is
/// answered with.
pub(crate) async fn begin_batch_approval(
    app: &SharedApp,
    attachments: &Arc<Mutex<Attachments>>,
    session_id: &str,
) -> Result<ApprovalTurn, ServerEvent> {
    let bus = validate_turn_context(app, attachments, session_id).await?;

    // The continuation of a turn that paused may start while a swap drains:
    // the drain waits for it.
    let Some(cancel) = TurnRunner::new(app.clone())
        .claim_continuation(session_id)
        .await
    else {
        return Err(turn_in_progress());
    };

    // Extract held Allow tools that were stored when the batch was emitted.
    let held = app
        .held_tools()
        .lock()
        .await
        .remove(session_id)
        .unwrap_or_default();

    Ok(ApprovalTurn { bus, cancel, held })
}

/// Mode control may target a live descendant of a session this connection
/// owns. No caller-supplied or persisted lineage can confer this authority.
pub(crate) async fn require_mode_owner(
    app: &SharedApp,
    attachments: &Arc<Mutex<Attachments>>,
    session_id: &str,
) -> anyhow::Result<()> {
    let exact_owner = require_input_owner(app, attachments, session_id).await;
    if exact_owner.is_ok() {
        return Ok(());
    }
    for ancestor in app.live_mode_ancestors(session_id).await {
        if require_input_owner(app, attachments, &ancestor)
            .await
            .is_ok()
        {
            return Ok(());
        }
    }
    exact_owner
}

/// Settings of a session belong to the client that owns its input. A
/// read-only attacher must not change a session another client works in.
pub(crate) async fn require_input_owner(
    app: &SharedApp,
    attachments: &Arc<Mutex<Attachments>>,
    session_id: &str,
) -> anyhow::Result<()> {
    let client_id = attachments.lock().await.by_session.get(session_id).copied();
    let owner = match client_id {
        Some(id) => app.is_input_owner(session_id, id).await,
        None => false,
    };
    if owner {
        Ok(())
    } else {
        Err(not_owner(session_id).into())
    }
}

/// What a client types goes to a session it owns the input of, or to a
/// child agent below one, at any depth: the owner of a tree's input owns
/// the input of every agent in it. A child's lineage is read from the
/// store, so a finished child is placed as a running one is.
pub(crate) async fn require_input_authority(
    app: &SharedApp,
    attachments: &Arc<Mutex<Attachments>>,
    session_id: &str,
) -> anyhow::Result<()> {
    let exact = require_input_owner(app, attachments, session_id).await;
    if exact.is_ok() {
        return Ok(());
    }
    let attached: Vec<(String, u64)> = attachments
        .lock()
        .await
        .by_session
        .iter()
        .map(|(id, client)| (id.clone(), *client))
        .collect();
    for (root, client) in attached {
        if root != session_id && app.may_read_descendant(&root, client, session_id).await {
            return Ok(());
        }
    }
    exact
}

fn not_owner(session_id: &str) -> rb_engine::Refusal {
    rb_engine::Refusal::new(
        rb_ipc::ErrorCode::NotOwner,
        format!("session {session_id} is owned by another client; this connection is read-only"),
    )
}
