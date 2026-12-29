//! The handlers `Dispatcher::dispatch` routes requests to that need only the
//! engine and the connection's attachments. A handler that takes `self` runs
//! off the read loop, spawned with the request's admission; one that takes
//! `&self` answers on the loop.

use crate::*;
use rb_engine::Operation as Admission;
use rb_engine::development::DevelopmentOp;
use rb_ipc::{
    ApprovalDecision, AskAction, CommandOrigin, ImageInput, McpAction, MentionPayload,
    RegisterAuthChoice,
};
use rb_schema::hook::{Framing, NoteSpec};

/// What `SetRunOptions` asks to change.
pub(crate) struct RunOptions {
    pub(crate) append_system_prompt: Option<String>,
    pub(crate) max_turns: Option<u32>,
    pub(crate) on_ask: Option<AskAction>,
    pub(crate) agent: Option<String>,
    pub(crate) permission_mode: Option<String>,
    pub(crate) child: bool,
}

/// What `PluginRequest` asks a plugin's handler.
pub(crate) struct PluginCall {
    pub(crate) plugin: String,
    pub(crate) method: String,
    pub(crate) params: serde_json::Value,
    pub(crate) id: u64,
    pub(crate) timeout_ms: Option<u64>,
}

/// What `RefineDictation` asks a model to clean up.
pub(crate) struct DictationRefine {
    pub(crate) text: String,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) prompt: String,
    pub(crate) temperature: Option<f32>,
}

impl Handler {
    /// The owner of `session_id` runs a development operation. The queue
    /// waits on its journal and the permission gate, so it runs off the loop.
    pub(crate) async fn development(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
        op: DevelopmentOp,
    ) {
        if let Err(e) = require_input_owner(&self.app, &self.attachments, &session_id).await {
            return reply.refused(e);
        }
        let app = self.app.clone();
        spawn_admitted(admission, async move {
            match app.run_development(&session_id, op).await {
                Ok(status) => reply.event(ServerEvent::DevelopmentStatus {
                    status: Box::new(status),
                }),
                Err(e) => reply.refused(e),
            }
        });
    }

    pub(crate) fn send_message(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
        content: String,
        mentions: Vec<MentionPayload>,
        images: Vec<ImageInput>,
    ) {
        tracing::info!(
            session_id,
            input_len = content.len(),
            mentions = mentions.len(),
            images = images.len(),
            "sending message"
        );
        // Spawn so the connection loop stays unblocked and can process
        // CancelTurn while the turn is in flight.
        let Handler { app, attachments } = self.clone();
        spawn_admitted(admission, async move {
            // Every mention first (preserving order), then the pictures, then
            // the raw typed text. MCP resources are read here. A picture that
            // cannot be taken in stops the message.
            let owner_text = content.clone();
            let user_blocks = match app
                .user_blocks(&session_id, content, mentions, images)
                .await
            {
                Ok(blocks) => blocks,
                Err(e) => return reply.refused(e),
            };
            start_client_turn(
                &app,
                reply,
                &attachments,
                session_id,
                TurnWork::OwnerMessage {
                    blocks: user_blocks,
                    text: owner_text,
                },
            )
            .await;
        });
    }

    pub(crate) fn child_steer(
        &self,
        reply: ReplyTo,
        admission: Admission,
        parent_id: String,
        child_id: String,
        action_id: String,
        message: String,
    ) {
        let Handler { app, attachments } = self.clone();
        spawn_admitted(admission, async move {
            #[cfg(test)]
            child_steer_admission_test_gate(&action_id).await;
            let attachments = attachments.lock().await;
            let Some(client_id) = attachments.by_session.get(&parent_id).copied() else {
                return reply.error("attach to the explicit parent first".into());
            };
            reply.result(
                app.child_steer(&parent_id, &child_id, client_id, action_id, message)
                    .await,
            );
        });
    }

    pub(crate) fn resume_child(
        &self,
        reply: ReplyTo,
        admission: Admission,
        parent_session_id: String,
        child_session_id: String,
        action_id: String,
        message: String,
    ) {
        let Handler { app, attachments } = self.clone();
        spawn_admitted(admission, async move {
            let attachments = attachments.lock().await;
            let Some(client_id) = attachments.by_session.get(&parent_session_id).copied() else {
                return reply.error("attach to the explicit parent first".into());
            };
            reply.result(
                app.resume_child(
                    &parent_session_id,
                    &child_session_id,
                    client_id,
                    &action_id,
                    &message,
                )
                .await,
            );
        });
    }

    pub(crate) fn run_command(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
        name: String,
        args: String,
        origin: CommandOrigin,
    ) {
        tracing::info!(session_id, command = %name, "running a command");
        // Spawned so the connection loop stays responsive (CancelTurn) while
        // the command, or the turn it starts, is in flight.
        let Handler { app, attachments } = self.clone();
        spawn_admitted(admission, async move {
            run_command(&app, reply, &attachments, session_id, name, args, origin).await;
        });
    }

    pub(crate) async fn inject(
        &self,
        reply: ReplyTo,
        session_id: String,
        note: NoteSpec,
        wake: bool,
        framing: Framing,
    ) {
        tracing::info!(session_id, key = %note.key, wake, ?framing, "injecting a note");
        let sender = {
            let attachments = self.attachments.lock().await;
            let owner = match attachments.by_session.get(&session_id) {
                Some(client_id) => self.app.is_input_owner(&session_id, *client_id).await,
                None => false,
            };
            rb_engine::inject::InjectSender {
                client: attachments.client.clone(),
                owner,
            }
        };
        match self
            .app
            .inject(&session_id, &sender, note, wake, framing)
            .await
        {
            Ok(()) => reply.send(Vec::new()),
            Err(e) => reply.refused(e),
        }
    }

    pub(crate) async fn answer(
        &self,
        reply: ReplyTo,
        admission: Admission,
        id: String,
        choice: String,
        values: Option<serde_json::Map<String, serde_json::Value>>,
    ) {
        // The owner of a session the question waits for answers it, as the
        // owner answers approvals. Two sessions that need one answer share
        // the question, and either's owner may give it. An answer may reload
        // sessions, so it runs off the read loop.
        let sessions = self.app.question_sessions(&id);
        // Never dispatch an answer without checking a current owner. A
        // question with the supplied id might appear after this lookup.
        if sessions.is_empty() {
            return reply.error(format!(
                "question {id} is not waiting: it was answered or withdrawn"
            ));
        }
        let mut refusal = None;
        for session_id in &sessions {
            match require_input_owner(&self.app, &self.attachments, session_id).await {
                Ok(()) => {
                    refusal = None;
                    break;
                }
                Err(e) => refusal = Some(e),
            }
        }
        if let Some(e) = refusal {
            return reply.refused(e);
        }
        tracing::info!(question = %id, choice = %choice, "answering a question");
        let app = self.app.clone();
        spawn_admitted(admission, async move {
            reply.result(app.answer_question(&id, choice, values).await);
        });
    }

    pub(crate) async fn batch_approval(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
        mut decisions: HashMap<String, ApprovalDecision>,
    ) {
        let Handler { app, attachments } = self;
        tracing::info!(
            session_id,
            count = decisions.len(),
            "handling batch approval"
        );
        // An answer to a call an MCP client waits on goes to that call. It
        // takes the owner's word as a paused turn does.
        if app.has_served_approvals(&session_id, &decisions).await {
            if let Err(e) = require_input_owner(app, attachments, &session_id).await {
                return reply.refused(e);
            }
            if let Err(error) = app
                .answer_served_approvals(&session_id, &mut decisions)
                .await
            {
                return reply.error(error.to_string());
            }
            app.retain_pending_decisions(&session_id, &mut decisions)
                .await;
            if decisions.is_empty() {
                return reply.send(Vec::new());
            }
        }
        // Guards and the turn slot are settled here, before the next request
        // is read, so a CancelTurn right behind the approval always finds the
        // turn it is meant to stop. The continuation itself runs the approved
        // tools and the rest of the turn, so it is spawned like SendMessage:
        // awaiting it inline would leave this loop deaf to CancelTurn until
        // the turn ended.
        let turn = match begin_batch_approval(app, attachments, &session_id).await {
            Ok(turn) => turn,
            Err(refusal) => return reply.event(refusal),
        };
        reply.send(Vec::new());
        let runner = TurnRunner::new(app.clone());
        spawn_admitted(admission, async move {
            let ApprovalTurn { bus, slot, held } = turn;
            runner
                .run(
                    session_id,
                    bus,
                    slot,
                    TurnWork::Approval { decisions, held },
                )
                .await;
        });
    }

    pub(crate) fn kill_job(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
        job_id: String,
    ) {
        tracing::info!(session_id, job_id, "killing job");
        // Spawn: a job that ignores SIGTERM takes a few seconds to die, and
        // the connection must keep reading meanwhile. The new state arrives
        // as `JobUpdated` on the session's bus.
        let app = self.app.clone();
        spawn_admitted(admission, async move {
            reply.result(app.kill_job(&session_id, &job_id).await);
        });
    }

    pub(crate) async fn list_queue(&self, reply: ReplyTo, session_id: String) {
        match self.app.list_queue(&session_id).await {
            Ok(queue) => reply.event(queue),
            Err(e) => reply.refused(e),
        }
    }

    pub(crate) async fn run_queue(&self, reply: ReplyTo, session_id: String) {
        tracing::info!(session_id, "running the queue");
        if let Err(e) = require_input_authority(&self.app, &self.attachments, &session_id).await {
            return reply.refused(e);
        }
        match self.app.run_queue(&session_id).await {
            Ok(_) => reply.send(Vec::new()),
            Err(e) => reply.refused(e),
        }
    }

    pub(crate) async fn call_served_tool(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
        call_id: String,
        call: rb_engine::ServedCall,
    ) {
        tracing::info!(session_id, call_id, tool = %call.name, "serving a tool call");
        // The call can wait for a person for as long as it takes: off the
        // loop, so its cancel and the approval that ends it are still read.
        let cancel = CancellationToken::new();
        self.attachments
            .lock()
            .await
            .served_calls
            .insert(call_id.clone(), cancel.clone());
        let Handler { app, attachments } = self.clone();
        spawn_admitted(admission, async move {
            let conn = reply.conn().clone();
            let progress_call = call_id.clone();
            let progress = Arc::new(move |message: String| {
                push(
                    &conn,
                    ServerEvent::ServedToolProgress {
                        call_id: progress_call.clone(),
                        message,
                    },
                );
            });
            let name = call.name.clone();
            let result = app
                .call_served_tool(&session_id, call, cancel, progress)
                .await;
            attachments.lock().await.served_calls.remove(&call_id);
            reply.event(replies::served_result(call_id, &name, result));
        });
    }

    pub(crate) async fn watch_served_tools(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
    ) {
        if self.app.get_bus(&session_id).await.is_none() {
            return reply.error(format!("no live session: {session_id}"));
        }
        let conn = reply.conn().clone();
        let mut changes = self.app.watch_served_tools(&session_id);
        // Ends with the connection, or with the session, whose watch closes.
        spawn_admitted(admission, async move {
            loop {
                tokio::select! {
                    () = conn.closed() => break,
                    changed = changes.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        push(&conn, ServerEvent::ServedToolsChanged {
                            session_id: session_id.clone(),
                        });
                    }
                }
            }
        });
        reply.send(Vec::new());
    }

    /// `ListClients`: the clients of a live session, with the id this
    /// connection has among them.
    pub(crate) fn list_clients(self, reply: ReplyTo, admission: Admission, session_id: String) {
        spawn_admitted(admission, async move {
            let you = self
                .attachments
                .lock()
                .await
                .by_session
                .get(&session_id)
                .copied();
            // Taken and queued with the roster held still.
            let mut waiting = Some(reply);
            self.app
                .with_client_roster(&session_id, |clients| {
                    if let Some(reply) = waiting.take() {
                        reply.event(ServerEvent::ClientList {
                            session_id: session_id.clone(),
                            clients,
                            you,
                        });
                    }
                })
                .await;
            if let Some(reply) = waiting {
                reply.error(format!("no live session: {session_id}"));
            }
        });
    }

    /// `DetachClient`: detach another client, or let go of a hold kept for
    /// one. The client hears who did it, then is detached as `DetachSession`
    /// detaches it, so a session something else holds stays.
    pub(crate) async fn detach_client(
        self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
        client_id: u64,
    ) {
        let (own, by) = {
            let attachments = self.attachments.lock().await;
            (
                attachments.by_session.get(&session_id).copied(),
                rb_ipc::ClientRef {
                    kind: attachments.client_kind,
                    name: attachments.client.clone(),
                    pid: attachments.peer,
                },
            )
        };
        if own == Some(client_id) {
            return reply.error(format!(
                "client {client_id} is this connection's own attachment to {session_id}: \
                 detach with DetachSession, or quit"
            ));
        }
        spawn_admitted(admission, async move {
            match self.app.tell_detached(&session_id, client_id, by).await {
                Ok(_) => {
                    // A session this was the last holder of ends with it,
                    // unless the client that asked holds it too.
                    release(&self.app, &session_id, client_id).await;
                    reply.event(ServerEvent::ClientDetached {
                        session_id,
                        client_id,
                    });
                }
                Err(error) => reply.refused(error),
            }
        });
    }

    pub(crate) async fn close_session_on_disconnect(&self, reply: ReplyTo, session_id: String) {
        let mut attachments = self.attachments.lock().await;
        if attachments.owned_sessions.contains_key(&session_id) {
            return reply.send(Vec::new());
        }
        // The connection holds the session from now on, attached or not:
        // a client that detaches from it (`mcp serve`) keeps it open, and
        // one that attaches and leaves meanwhile does not end it.
        let client = attachments.attach_client();
        let Some(hold) = self
            .app
            .hold_session(&session_id, client, reply.conn().clone())
            .await
        else {
            return reply.error(format!("no live session: {session_id}"));
        };
        if attachments.closed {
            drop(attachments);
            release(&self.app, &session_id, hold).await;
            return reply.send(Vec::new());
        }
        attachments.owned_sessions.insert(session_id, hold);
        reply.send(Vec::new());
    }

    pub(crate) fn list_served_tools(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
    ) {
        // Off the loop, so a slow config read holds up no request behind it.
        let app = self.app.clone();
        spawn_admitted(admission, async move {
            reply.result(
                app.list_served_tools(&session_id)
                    .await
                    .map(|tools| vec![ServerEvent::ServedTools { session_id, tools }]),
            );
        });
    }

    pub(crate) fn mcp_server_action(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
        server: String,
        action: McpAction,
    ) {
        tracing::info!(session_id, server = %server, ?action, "MCP server action");
        // A reconnect waits for the server, a sign-in for the browser: off
        // the read loop.
        let app = self.app.clone();
        spawn_admitted(admission, async move {
            let tx_url = reply.conn().clone();
            let url_session = session_id.clone();
            let url_server = server.clone();
            let show_url = Box::new(move |url: String| {
                push(
                    &tx_url,
                    ServerEvent::McpAuthUrl {
                        session_id: url_session.clone(),
                        server: url_server.clone(),
                        url,
                    },
                );
            });
            reply.result(app.mcp_action(&session_id, &server, action, show_url).await);
        });
    }

    pub(crate) async fn plugin_request(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: Option<String>,
        call: PluginCall,
    ) {
        let PluginCall {
            plugin,
            method,
            params,
            id,
            timeout_ms,
        } = call;
        tracing::info!(?session_id, plugin = %plugin, method = %method, "plugin request");
        // What a handler does is the plugin's business, and a handler may
        // change the session, so only the session's owner may ask. A read-only
        // client's UI reads the payloads it was sent.
        if let Some(session_id) = &session_id
            && let Err(e) = require_input_owner(&self.app, &self.attachments, session_id).await
        {
            return reply.event(replies::plugin_reply(
                id,
                plugin,
                method,
                Err(e.to_string()),
            ));
        }
        let client = self.attachments.lock().await.client.clone();
        // A handler may wait for as long as it is given: off the loop.
        let app = self.app.clone();
        spawn_admitted(admission, async move {
            let ended = app
                .plugin_request(
                    session_id.as_deref(),
                    &client,
                    &plugin,
                    &method,
                    params,
                    timeout_ms.map(std::time::Duration::from_millis),
                )
                .await;
            reply.event(replies::plugin_reply(id, plugin, method, ended));
        });
    }

    pub(crate) async fn reload_daemon_scripts(&self, reply: ReplyTo) {
        tracing::info!("reloading the daemon scripts");
        let before = self.app.provider_usage_epoch();
        let result = self.app.reload_all_config().await;
        if self.app.provider_usage_epoch() != before {
            self.app.broadcast_provider_usage_invalidation().await;
        }
        reply.result(result);
    }

    pub(crate) fn refine_dictation(
        &self,
        reply: ReplyTo,
        admission: Admission,
        refine: DictationRefine,
    ) {
        let DictationRefine {
            text,
            provider,
            model,
            prompt,
            temperature,
        } = refine;
        tracing::info!(provider = %provider, model = %model, len = text.len(), "refining dictation");
        // Spawn so the (possibly multi-second) completion never blocks the
        // connection loop.
        let app = self.app.clone();
        spawn_admitted(admission, async move {
            match app
                .refine_dictation(&text, &provider, &model, &prompt, temperature)
                .await
            {
                Ok(refined) => reply.event(ServerEvent::DictationRefined { text: refined }),
                Err(e) => {
                    // Don't lose the user's words: fall back to the raw
                    // transcript (mirrors the dictate script's
                    // `cleaned || raw`). `text` is still owned here.
                    tracing::warn!(error = %e, "dictation refine failed; inserting raw transcript");
                    reply.event(ServerEvent::DictationRefined { text });
                }
            }
        });
    }

    pub(crate) async fn list_provider_usage(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: String,
        request_id: String,
    ) {
        if let Err(e) = require_input_owner(&self.app, &self.attachments, &session_id).await {
            tracing::warn!(%e, "provider usage query refused");
            return reply.event(ServerEvent::ProviderUsageFailed {
                session_id,
                request_id,
            });
        }
        let app = self.app.clone();
        spawn_admitted(admission, async move {
            match app.provider_usage(&session_id).await {
                Ok((epoch, providers)) => reply.event(ServerEvent::ProviderUsageList {
                    session_id,
                    request_id,
                    epoch,
                    providers,
                }),
                Err(error) => {
                    tracing::warn!(%error, "provider usage query failed");
                    reply.event(ServerEvent::ProviderUsageFailed {
                        session_id,
                        request_id,
                    });
                }
            }
        });
    }

    pub(crate) async fn verify_providers(&self, reply: ReplyTo, admission: Admission) {
        tracing::info!("verifying provider endpoints");
        // Probe unverified key-set openai-compat providers off the connection
        // loop so the picker never blocks on the network. Each probe is
        // bounded; when all settle, re-emit the provider list (with updated
        // verification) and signal completion so the picker clears its
        // "verifying…" state.
        let app = self.app.clone();
        let session = sole_session(&self.attachments).await;
        spawn_admitted(admission, async move {
            let candidates = app.providers_to_verify().await;
            let mut handles = Vec::new();
            for name in candidates {
                let app = app.clone();
                handles.push(tokio::spawn(async move {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(8),
                        app.verify_provider(&name),
                    )
                    .await;
                }));
            }
            for h in handles {
                let _ = h.await;
            }
            let listing = app.list_providers(session.as_deref()).await;
            reply.send(vec![
                replies::provider_list(listing),
                ServerEvent::ProviderVerificationDone,
            ]);
        });
    }

    pub(crate) fn provider_login(
        &self,
        reply: ReplyTo,
        admission: Admission,
        session_id: Option<String>,
    ) {
        tracing::info!(?session_id, "provider login (openai-chatgpt) requested");
        // Spawn so the interactive OAuth flow (browser + loopback wait,
        // potentially a minute) never blocks the connection loop. Progress
        // and result stream back over this connection's channel: the daemon
        // is a separate process, so the flow's browser-open and stdout do not
        // touch the TUI's terminal.
        let app = self.app.clone();
        spawn_admitted(admission, async move {
            // The URL comes while the sign-in waits for the browser, before
            // the reply.
            let tx_url = reply.conn().clone();
            let on_url = move |url: &str| {
                push(
                    &tx_url,
                    ServerEvent::ProviderLoginUrl {
                        url: url.to_string(),
                    },
                );
            };
            let before = app.provider_usage_epoch();
            let events = app.provider_login(session_id.as_deref(), on_url).await;
            if app.provider_usage_epoch() != before {
                app.broadcast_provider_usage_invalidation().await;
            }
            reply.send(events);
        });
    }

    pub(crate) async fn list_providers(&self, reply: ReplyTo) {
        tracing::info!("listing providers");
        let session = sole_session(&self.attachments).await;
        let listing = self.app.list_providers(session.as_deref()).await;
        reply.result(Ok(vec![replies::provider_list(listing)]));
    }

    pub(crate) async fn register_provider(
        &self,
        reply: ReplyTo,
        session_id: String,
        provider: String,
        auth: RegisterAuthChoice,
    ) {
        // Log the method but never the key material.
        let method = match &auth {
            RegisterAuthChoice::Env => "env",
            RegisterAuthChoice::Stored { .. } => "stored",
            RegisterAuthChoice::OAuth => "oauth",
        };
        tracing::info!(session_id, provider = %provider, method, "registering provider");
        let before = self.app.provider_usage_epoch();
        let result = self
            .app
            .register_provider(&session_id, provider, auth)
            .await;
        if self.app.provider_usage_epoch() != before {
            self.app.broadcast_provider_usage_invalidation().await;
        }
        reply.result(result);
    }

    pub(crate) async fn list_models(&self, reply: ReplyTo, provider: Option<String>) {
        tracing::info!(provider = ?provider, "listing models");
        let session = sole_session(&self.attachments).await;
        let result = match provider {
            // A named provider lists just that provider's models.
            Some(p) => self
                .app
                .list_models(Some(&p), session.as_deref())
                .await
                .map(|listing| vec![replies::model_list(listing)]),
            // No provider means "span every registered provider", returning
            // one flat, provider-qualified list.
            None => {
                let listing = self.app.list_models_all_providers(session.as_deref()).await;
                Ok(vec![replies::model_list(listing)])
            }
        };
        reply.result(result);
    }

    pub(crate) async fn list_permission_modes(
        &self,
        reply: ReplyTo,
        session_id: String,
        picker_id: Option<u64>,
    ) {
        tracing::info!(session_id, "listing permission modes");
        if let Err(e) = require_mode_owner(&self.app, &self.attachments, &session_id).await {
            return reply.result(Err(e));
        }
        reply.result(
            self.app
                .list_permission_modes(&session_id)
                .await
                .map(|listing| vec![replies::mode_list(listing, picker_id)]),
        );
    }

    pub(crate) async fn set_permission_mode(
        &self,
        reply: ReplyTo,
        session_id: String,
        mode: String,
    ) {
        tracing::info!(session_id, mode = %mode, "setting permission mode");
        if let Err(e) = require_mode_owner(&self.app, &self.attachments, &session_id).await {
            return reply.result(Err(e));
        }
        reply.result(self.app.set_permission_mode(&session_id, mode).await);
    }

    pub(crate) async fn rewind_session(
        &self,
        reply: ReplyTo,
        session_id: String,
        message_id: String,
        expected_revision: u64,
        restore: rb_ipc::SnapshotRestore,
    ) {
        tracing::info!(session_id, message_id, ?restore, "rewinding session");
        // The owner decides what the conversation holds, as with the
        // permission mode.
        let result = match require_input_owner(&self.app, &self.attachments, &session_id).await {
            Ok(()) => {
                self.app
                    .clone()
                    .rewind_session(&session_id, &message_id, expected_revision, restore)
                    .await
            }
            Err(e) => Ok(vec![ServerEvent::HistoryRefused {
                session_id,
                op: rb_ipc::HistoryOp::Rewind,
                reason: rb_ipc::HistoryRefusal::NotOwner,
                message: e.to_string(),
            }]),
        };
        reply.result(result);
    }

    pub(crate) async fn redo_restore(&self, reply: ReplyTo, session_id: String) {
        tracing::info!(session_id, "putting the last code restore back");
        let result = match require_input_owner(&self.app, &self.attachments, &session_id).await {
            Ok(()) => self.app.clone().redo_restore(&session_id).await,
            Err(e) => Ok(vec![ServerEvent::HistoryRefused {
                session_id,
                op: rb_ipc::HistoryOp::Redo,
                reason: rb_ipc::HistoryRefusal::NotOwner,
                message: e.to_string(),
            }]),
        };
        reply.result(result);
    }

    pub(crate) async fn cancel_agent(
        &self,
        reply: ReplyTo,
        session_id: String,
        child_session_id: String,
    ) {
        if let Err(e) = require_input_owner(&self.app, &self.attachments, &session_id).await {
            return reply.result(Err(e));
        }
        reply.result(
            self.app
                .cancel_agent(&session_id, &child_session_id)
                .await
                .map(|()| {
                    vec![ServerEvent::Info {
                        message: format!("cancelling agent {child_session_id}"),
                    }]
                }),
        );
    }

    /// Apply an isolated child's changes to the session's workspace, or
    /// discard them: the input owner decides, as with a rewind.
    pub(crate) async fn apply_child_changes(
        &self,
        reply: ReplyTo,
        session_id: String,
        spawn_id: String,
        action_id: String,
        paths: Option<Vec<String>>,
        discard: bool,
    ) {
        tracing::info!(
            session_id,
            spawn_id,
            discard,
            "applying an isolated child's changes"
        );
        if !(1..=128).contains(&action_id.len()) {
            return reply.error("invalid action id".into());
        }
        if let Err(e) = require_input_owner(&self.app, &self.attachments, &session_id).await {
            return reply.result(Err(e));
        }
        reply.result(
            self.app
                .apply_child_changes_client(&session_id, &spawn_id, paths, discard, &action_id)
                .await
                .map(|changes| {
                    vec![ServerEvent::ChildChangesApplied {
                        session_id,
                        spawn_id: changes.spawn_id,
                        applied: changes.applied,
                        already_applied: changes.already_applied,
                        conflicts: changes.conflicts,
                        refused: changes.refused,
                        workspace_removed: changes.workspace_removed,
                    }]
                }),
        );
    }
}

/// The session this connection is attached to, when it is attached to
/// exactly one. The provider and model lists name no session, and each
/// session has its own selection: the lists report as current the selection
/// of the session a client is looking at, and with none or several the one a
/// new session gets.
async fn sole_session(attachments: &Arc<Mutex<Attachments>>) -> Option<String> {
    let attachments = attachments.lock().await;
    let mut sessions = attachments.by_session.keys();
    match (sessions.next(), sessions.next()) {
        (Some(id), None) => Some(id.clone()),
        _ => None,
    }
}
