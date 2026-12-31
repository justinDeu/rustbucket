//! The `match` from a `ClientRequest` to the handler that answers it.
//!
//! Every variant has its own arm, and the arm says where the request runs:
//! inline on the read loop, spawned off it, or in an ordered lane. A new
//! variant does not compile until it is given an arm.

use crate::*;
use rb_engine::Operation as Admission;
use rb_engine::development::DevelopmentOp;

/// The requests a fenced handoff still answers: they stop work or only read
/// state, so they can neither change a checkpoint nor start a turn.
fn passes_handoff_fence(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::Shutdown
            | ClientRequest::CancelTurn { .. }
            | ClientRequest::KillJob { .. }
            // What a drain waits for, stopped by the owner, and the drain
            // itself: a swap never wedges the daemon.
            | ClientRequest::CancelAgent { .. }
            | ClientRequest::CancelMonitor { .. }
            | ClientRequest::CancelSwap { .. }
            | ClientRequest::CancelServedTool { .. }
            | ClientRequest::WatchChild { .. }
            | ClientRequest::UnwatchChild { .. }
            | ClientRequest::GetVersion
            | ClientRequest::Returning
            | ClientRequest::GetSessionStatus { .. }
            | ClientRequest::CostReport { .. }
            | ClientRequest::ListSessions { .. }
            | ClientRequest::SearchSessions { .. }
            | ClientRequest::ListQueue { .. }
            // A client that reconnects or switches its view during a long
            // drain still sees its sessions.
            | ClientRequest::AttachSession { .. }
            | ClientRequest::Subscribe { .. }
            | ClientRequest::DetachSession { .. }
            | ClientRequest::LoadTranscript { .. }
            | ClientRequest::ListTurns { .. }
            | ClientRequest::ListJobs { .. }
            | ClientRequest::ListRuns { .. }
            // The clients of a session are looked at and let go of while a
            // swap drains, as a session's own attach and detach are.
            | ClientRequest::ListLive { .. }
            | ClientRequest::ListClients { .. }
            | ClientRequest::ResolveSession { .. }
            | ClientRequest::DetachClient { .. }
    )
}

/// Requests that finish work a swap's drain waits for, or only queue: an
/// approval's or a question's answer, and input, which waits in the queue
/// until the swap is over. Admitted until the drain closes admission.
fn continues_running_work(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::BatchApprovalResponse { .. }
            | ClientRequest::Answer { .. }
            | ClientRequest::SubmitInput { .. }
    )
}

#[cfg(test)]
pub(crate) const CHILD_STEER_ADMISSION_TEST_ID: &str = "__admission-test__";
#[cfg(test)]
static CHILD_STEER_ADMISSION_TEST_GATE: std::sync::OnceLock<(
    tokio::sync::Notify,
    tokio::sync::Notify,
)> = std::sync::OnceLock::new();

#[cfg(test)]
pub(crate) fn child_steer_admission_test_gate_handle()
-> &'static (tokio::sync::Notify, tokio::sync::Notify) {
    CHILD_STEER_ADMISSION_TEST_GATE.get_or_init(Default::default)
}

#[cfg(test)]
pub(crate) async fn child_steer_admission_test_gate(action_id: &str) {
    if action_id == CHILD_STEER_ADMISSION_TEST_ID {
        let (entered, release) = child_steer_admission_test_gate_handle();
        entered.notify_one();
        release.notified().await;
    }
}

/// What the read loop does once a request is handled.
pub(crate) enum Flow {
    /// Read the next request.
    Continue,
    /// Stop reading: the client asked the daemon to shut down.
    Stop,
}

/// What a request handled off the read loop runs with: the engine and this
/// connection's attachments. Cheap to clone, and owned, so a spawned task or
/// a lane job holds its own.
#[derive(Clone)]
pub(crate) struct Handler {
    pub(crate) app: SharedApp,
    pub(crate) attachments: Arc<Mutex<Attachments>>,
}

/// One connection's request dispatch: what every handler shares, and the
/// ordered lanes some requests run in.
pub(crate) struct Dispatcher<'a> {
    handler: Handler,
    conn: ConnTx,
    shutdown_tx: &'a Arc<watch::Sender<bool>>,
    connections: &'a Arc<AtomicUsize>,
    build_id: &'a Arc<str>,
    /// One lane per session (and per session's input), created on first use.
    /// A session's lane outlives a CloseSession: `OpenSession { resume }`
    /// reuses the id, and requests for the reopened session must still queue
    /// behind the close.
    session_lanes: HashMap<LaneKey, Lane>,
    /// Every team operation on this connection, so `CreateTeamFromTemplate`
    /// is done before the `AddTeamMember` behind it runs.
    team_lane: Lane,
    /// The process on the other end, when the kernel told it.
    peer: Option<i32>,
}

/// Why a request that grants self-dev rights is refused: it came from a
/// process the daemon started.
/// What a process the daemon started (a tool, a hook, a job, under its
/// marker) may never ask: self-dev rights and a swap's cancel are the
/// owner's. `None` for any other request.
fn refused_from_daemon_process(request: &ClientRequest) -> Option<&'static str> {
    match request {
        ClientRequest::SetSelfDev { enabled: true, .. }
        | ClientRequest::OpenSession { self_dev: true, .. } => Some(
            "self-dev rights are the owner's to give, from a terminal or the TUI: this request \
             comes from a process the daemon started",
        ),
        ClientRequest::CancelSwap { .. } => {
            Some("a process the daemon started cannot cancel a daemon swap")
        }
        ClientRequest::DetachClient { .. } => Some(
            "detaching a client is the owner's, from a terminal or the TUI: this request comes \
             from a process the daemon started",
        ),
        _ => None,
    }
}

/// Run `job` off the read loop, so the loop goes on reading (a `CancelTurn`
/// must always get through). The request stays admitted until `job` ends.
pub(crate) fn spawn_admitted(
    admission: Admission,
    job: impl std::future::Future<Output = ()> + Send + 'static,
) {
    tokio::spawn(async move {
        let _admission = admission;
        job.await;
    });
}

impl<'a> Dispatcher<'a> {
    pub(crate) fn new(
        app: &SharedApp,
        attachments: &Arc<Mutex<Attachments>>,
        conn: &ConnTx,
        shutdown_tx: &'a Arc<watch::Sender<bool>>,
        connections: &'a Arc<AtomicUsize>,
        build_id: &'a Arc<str>,
    ) -> Self {
        Self {
            handler: Handler {
                app: app.clone(),
                attachments: attachments.clone(),
            },
            conn: conn.clone(),
            shutdown_tx,
            connections,
            build_id,
            session_lanes: HashMap::new(),
            team_lane: Lane::new(conn),
            peer: None,
        }
    }

    pub(crate) fn with_peer(mut self, peer: Option<i32>) -> Self {
        self.peer = peer;
        self
    }

    /// Whether the peer is a process the daemon started: a tool, a hook, a
    /// job. Such a process may not grant self-dev rights.
    fn peer_started_by_daemon(&self) -> bool {
        self.peer.is_some_and(|pid| {
            crate::control::server::started_by_daemon(pid, self.handler.app.data_dir())
        })
    }

    /// A clone of what handlers run with, for one that leaves the loop.
    fn owned(&self) -> Handler {
        self.handler.clone()
    }

    /// Queue `job` in the lane `key` names. Requests that wait on something
    /// that outlives a request (the session lock, held for a whole turn, or
    /// a child agent running to completion) or that change this connection's
    /// attachments run in a lane, off the loop, so CancelTurn keeps being
    /// read. A lane runs its requests one at a time in arrival order, so an
    /// attach is settled before the detach or close queued behind it.
    fn in_lane(
        &mut self,
        key: LaneKey,
        admission: Admission,
        job: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let lane = match key {
            LaneKey::Teams => &self.team_lane,
            key @ (LaneKey::Session(_) | LaneKey::Input(_)) => {
                let conn = &self.conn;
                self.session_lanes
                    .entry(key)
                    .or_insert_with(|| Lane::new(conn))
            }
        };
        lane.submit(async move {
            let _admission = admission;
            job.await;
        });
    }

    /// Handle one request a client sent on this connection, answering it on
    /// `reply`. Requests that wait on a turn, a lane or the network are
    /// spawned or queued in a lane, so the loop goes on reading.
    pub(crate) async fn dispatch(&mut self, request: ClientRequest, reply: ReplyTo) -> Flow {
        // Keep protocol-level work admitted through its spawned task/lane, not
        // merely until dispatch enqueues it. This also fences direct mutations.
        let admission =
            match self.handler.app.admit_mutation() {
                Ok(admission) => admission,
                // Stopping work and reading state stay possible during a
                // handoff: a user must be able to cancel the tool a drain waits
                // on, and to ask what is going on.
                Err(_) if passes_handoff_fence(&request) => rb_engine::Operation::unfenced(),
                Err(error) if continues_running_work(&request) => {
                    match self.handler.app.admit_running() {
                        Ok(admission) => admission,
                        Err(_) => {
                            reply.refused(anyhow::Error::from(rb_engine::Refusal::new(
                        rb_ipc::ErrorCode::HandoffInProgress,
                        format!("daemon reload in progress; try again when it finishes ({error})"),
                    )));
                            return Flow::Continue;
                        }
                    }
                }
                Err(error) => {
                    reply.refused(anyhow::Error::from(rb_engine::Refusal::new(
                        rb_ipc::ErrorCode::HandoffInProgress,
                        format!("daemon reload in progress; try again when it finishes ({error})"),
                    )));
                    return Flow::Continue;
                }
            };
        if let Some(why) = refused_from_daemon_process(&request)
            && self.peer_started_by_daemon()
        {
            reply.refused(anyhow::anyhow!(why));
            return Flow::Continue;
        }
        let h = &self.handler;
        match request {
            ClientRequest::Shutdown => {
                self.shutdown(reply);
                return Flow::Stop;
            }

            // Child observation.
            ClientRequest::WatchChild {
                observer_id,
                parent_session_id,
                child_session_id,
            } => {
                handle_watch_child(
                    &h.app,
                    reply,
                    &h.attachments,
                    observer_id,
                    parent_session_id,
                    child_session_id,
                )
                .await;
            }
            ClientRequest::UnwatchChild { observer_id } => {
                h.attachments.lock().await.observations.remove(&observer_id);
                reply.send(Vec::new());
            }

            // Durable development operations.
            ClientRequest::DevelopmentSubmit {
                session_id,
                request,
            } => {
                h.development(reply, admission, session_id, DevelopmentOp::Submit(request))
                    .await;
            }
            ClientRequest::DevelopmentStatus {
                session_id,
                operation_id,
            } => {
                h.development(
                    reply,
                    admission,
                    session_id,
                    DevelopmentOp::Status { operation_id },
                )
                .await;
            }
            ClientRequest::DevelopmentCancel {
                session_id,
                operation_id,
            } => {
                h.development(
                    reply,
                    admission,
                    session_id,
                    DevelopmentOp::Cancel { operation_id },
                )
                .await;
            }

            // Turns and what steers them.
            ClientRequest::SendMessage {
                session_id,
                content,
                mentions,
                images,
            } => h.send_message(reply, admission, session_id, content, mentions, images),
            ClientRequest::ChildSteer {
                parent_id,
                child_id,
                action_id,
                message,
            } => h.child_steer(reply, admission, parent_id, child_id, action_id, message),
            ClientRequest::ResumeChild {
                parent_session_id,
                child_session_id,
                action_id,
                message,
            } => h.resume_child(
                reply,
                admission,
                parent_session_id,
                child_session_id,
                action_id,
                message,
            ),
            ClientRequest::RunCommand {
                session_id,
                name,
                args,
                origin,
            } => h.run_command(reply, admission, session_id, name, args, origin),
            ClientRequest::Inject {
                session_id,
                note,
                wake,
                framing,
            } => h.inject(reply, session_id, note, wake, framing).await,
            ClientRequest::Answer { id, choice, values } => {
                h.answer(reply, admission, id, choice, values).await;
            }
            ClientRequest::BatchApprovalResponse {
                session_id,
                decisions,
            } => {
                h.batch_approval(reply, admission, session_id, decisions)
                    .await
            }
            ClientRequest::CancelTurn { session_id } => self.cancel_turn(reply, session_id).await,
            ClientRequest::KillJob { session_id, job_id } => {
                h.kill_job(reply, admission, session_id, job_id);
            }

            // The input queue. What a client types goes through the session's
            // input lane.
            ClientRequest::ListQueue { session_id } => h.list_queue(reply, session_id).await,
            ClientRequest::RunQueue { session_id } => h.run_queue(reply, session_id).await,
            ClientRequest::SubmitInput {
                diagrams,
                session_id,
                content,
                mentions,
                delivery,
                images,
                client_msg_id,
            } => self.in_lane(
                LaneKey::Input(session_id.clone()),
                admission,
                self.owned().submit_input(
                    reply,
                    diagrams,
                    session_id,
                    rb_engine::turns::Submission {
                        content,
                        mentions,
                        images,
                        delivery,
                        client_msg_id,
                    },
                ),
            ),
            ClientRequest::EditQueued {
                session_id,
                client_msg_id,
                content,
                mentions,
                images,
            } => self.in_lane(
                LaneKey::Input(session_id.clone()),
                admission,
                self.owned().edit_queued(
                    reply,
                    session_id,
                    client_msg_id,
                    content,
                    mentions,
                    images,
                ),
            ),
            ClientRequest::RemoveQueued {
                session_id,
                client_msg_id,
            } => self.in_lane(
                LaneKey::Input(session_id.clone()),
                admission,
                self.owned().remove_queued(reply, session_id, client_msg_id),
            ),
            ClientRequest::InterruptForQueue {
                session_id,
                transition_id,
            } => self.in_lane(
                LaneKey::Input(session_id.clone()),
                admission,
                self.owned()
                    .interrupt_for_queue(reply, session_id, transition_id),
            ),

            // Tools served to an MCP client.
            ClientRequest::CallServedTool {
                session_id,
                call_id,
                name,
                arguments,
                tool_use_id,
            } => {
                h.call_served_tool(
                    reply,
                    admission,
                    session_id,
                    call_id,
                    rb_engine::ServedCall {
                        name,
                        arguments,
                        tool_use_id,
                    },
                )
                .await;
            }
            ClientRequest::WatchServedTools { session_id } => {
                h.watch_served_tools(reply, admission, session_id).await;
            }
            ClientRequest::CloseSessionOnDisconnect { session_id } => {
                h.close_session_on_disconnect(reply, session_id).await;
            }
            ClientRequest::Returning => {
                tracing::info!("the client says it comes back on a new connection");
                h.attachments.lock().await.returning = true;
                reply.send(Vec::new());
            }
            ClientRequest::CancelServedTool { call_id } => {
                if let Some(call) = h.attachments.lock().await.served_calls.get(&call_id) {
                    call.cancel();
                }
                reply.send(Vec::new());
            }
            ClientRequest::ListServedTools { session_id } => {
                h.list_served_tools(reply, admission, session_id);
            }

            // MCP servers and plugins.
            ClientRequest::McpServerAction {
                session_id,
                server,
                action,
            } => h.mcp_server_action(reply, admission, session_id, server, action),
            ClientRequest::McpStatus { session_id } => {
                reply.result(h.app.mcp_status(&session_id).await);
            }
            ClientRequest::ListMcpResources { session_id } => {
                reply.result(h.app.mcp_resources(&session_id).await);
            }
            ClientRequest::McpAuthCallback {
                session_id,
                server,
                redirect_url,
            } => reply.result(h.app.mcp_auth_callback(&session_id, &server, &redirect_url)),
            ClientRequest::PluginRequest {
                session_id,
                plugin,
                method,
                params,
                id,
                timeout_ms,
            } => {
                h.plugin_request(
                    reply,
                    admission,
                    session_id,
                    PluginCall {
                        plugin,
                        method,
                        params,
                        id,
                        timeout_ms,
                    },
                )
                .await;
            }
            ClientRequest::ListPlugins { session_id } => {
                tracing::info!(session_id = ?session_id, "listing plugins");
                reply.result(h.app.list_plugins(session_id.as_deref()).await);
            }
            ClientRequest::ReloadDaemonScripts => h.reload_daemon_scripts(reply).await,

            // Providers and models.
            ClientRequest::RefineDictation {
                text,
                provider,
                model,
                prompt,
                temperature,
            } => h.refine_dictation(
                reply,
                admission,
                DictationRefine {
                    text,
                    provider,
                    model,
                    prompt,
                    temperature,
                },
            ),
            ClientRequest::ListProviderUsage {
                session_id,
                request_id,
            } => {
                h.list_provider_usage(reply, admission, session_id, request_id)
                    .await;
            }
            ClientRequest::VerifyProviders => h.verify_providers(reply, admission).await,
            ClientRequest::ProviderLogin { session_id } => {
                h.provider_login(reply, admission, session_id);
            }
            ClientRequest::ListProviders => h.list_providers(reply).await,
            ClientRequest::SetProvider {
                session_id,
                provider,
            } => {
                tracing::info!(session_id, provider = %provider, "setting provider");
                reply.result(h.app.set_provider(&session_id, provider).await);
            }
            ClientRequest::RegisterProvider {
                session_id,
                provider,
                auth,
            } => h.register_provider(reply, session_id, provider, auth).await,
            ClientRequest::ListModels { provider } => h.list_models(reply, provider).await,
            ClientRequest::SetModel { session_id, model } => {
                tracing::info!(session_id, model = %model, "setting model");
                reply.result(h.app.set_model(&session_id, model).await);
            }
            ClientRequest::SetReasoningEffort { session_id, effort } => {
                reply.result(h.app.set_reasoning_effort(&session_id, effort).await);
            }

            // Sessions.
            ClientRequest::OpenSession {
                resume,
                provider,
                model,
                cwd,
                add_dirs,
                plugin_dirs,
                trust_workspace,
                grants,
                session_id,
                selection_override,
                self_dev,
                dangerous,
                unlock,
            } => {
                tracing::info!(resuming = resume.is_some(), provider = %provider, model = %model, "opening session");
                let options = rb_engine::OpenOptions {
                    add_dirs,
                    plugin_dirs,
                    trust_workspace,
                    grants,
                    session_id,
                    override_provider: selection_override.as_ref().and_then(|s| s.provider.clone()),
                    override_model: selection_override.as_ref().and_then(|s| s.model.clone()),
                    // The client's kind, which `open_session` reads.
                    origin: Default::default(),
                    self_dev,
                    dangerous,
                    unlocked: unlock,
                    // A tool, a hook or a job opens no session with self-dev
                    // rights, a resumed one's saved grant included.
                    from_daemon_process: self.peer_started_by_daemon(),
                };
                self.open_session(reply, resume, provider, model, cwd, options)
                    .await;
            }
            ClientRequest::SetSelfDev {
                session_id,
                enabled,
            } => {
                let h = self.owned();
                if let Err(error) = require_input_owner(&h.app, &h.attachments, &session_id).await {
                    reply.refused(error);
                    return Flow::Continue;
                }
                reply.result(
                    h.app
                        .set_selfdev(&session_id, enabled)
                        .await
                        .map(|event| vec![event]),
                );
            }
            ClientRequest::ListSessions {
                directory,
                text,
                updated_from,
                updated_to,
            } => {
                tracing::info!(
                    by_directory = directory.is_some(),
                    by_text = text.is_some(),
                    "listing sessions"
                );
                let filter = rb_engine::SessionFilter {
                    directory,
                    text,
                    updated_from,
                    updated_to,
                };
                reply.result(
                    h.app
                        .list_sessions(&filter)
                        .await
                        .map(|sessions| vec![ServerEvent::SessionList { sessions }]),
                );
            }
            ClientRequest::RenameSession { session_id, title } => {
                tracing::info!(session_id, "renaming session");
                reply.result(h.app.rename_session(&session_id, &title).await);
            }
            ClientRequest::ExportDiagram {
                session_id,
                message_id,
                index,
                path,
            } => {
                let app = h.app.clone();
                spawn_admitted(admission, async move {
                    reply.result(
                        app.export_diagram(&session_id, &message_id, index, &path)
                            .await,
                    );
                });
            }
            ClientRequest::ExportSession {
                session_id,
                path,
                format,
            } => {
                tracing::info!(session_id, path = ?path, ?format, "exporting session");
                reply.result(
                    h.app
                        .export_session(&session_id, path.as_deref(), format)
                        .await,
                );
            }
            ClientRequest::ListLive { directory } => {
                let app = h.app.clone();
                spawn_admitted(admission, async move {
                    let sessions = app.live_sessions(directory.as_deref()).await;
                    reply.event(ServerEvent::LiveSessions { sessions });
                });
            }
            ClientRequest::ListClients { session_id } => {
                self.owned().list_clients(reply, admission, session_id);
            }
            ClientRequest::ResolveSession { session_id } => {
                let app = h.app.clone();
                spawn_admitted(admission, async move {
                    reply.result(app.resolve_session(&session_id).await.map(|(root, child)| {
                        vec![ServerEvent::SessionResolved {
                            session_id,
                            root,
                            child,
                        }]
                    }));
                });
            }
            ClientRequest::DetachClient {
                session_id,
                client_id,
            } => {
                self.owned()
                    .detach_client(reply, admission, session_id, client_id)
                    .await;
            }
            ClientRequest::GetSessionStatus { session_id } => {
                // Off the loop: the status of a session that is closing
                // waits for the close.
                let app = h.app.clone();
                spawn_admitted(admission, async move {
                    let activity = app.session_status(&session_id).await;
                    reply.result(Ok(vec![replies::session_status(session_id, activity)]));
                });
            }
            ClientRequest::LoadTranscript {
                session_id,
                before,
                max_bytes,
            } => {
                // A session this connection is attached to, or a descendant
                // of one whose input it owns (a finished child's view).
                let attached: Vec<(String, u64)> = h
                    .attachments
                    .lock()
                    .await
                    .by_session
                    .iter()
                    .map(|(id, client)| (id.clone(), *client))
                    .collect();
                // Off the loop: while a turn runs the page is read from the
                // log, and a message the log lacks waits for the record.
                let app = h.app.clone();
                spawn_admitted(admission, async move {
                    if !attached.iter().any(|(id, _)| *id == session_id) {
                        let mut descends = false;
                        for (parent, owner) in &attached {
                            if app.may_read_descendant(parent, *owner, &session_id).await {
                                descends = true;
                                break;
                            }
                        }
                        if !descends {
                            return reply.error(format!(
                                "session {session_id} is not attached on this connection, and \
                                 no session this connection owns spawned it"
                            ));
                        }
                    }
                    reply.result(app.transcript_page(&session_id, &before, max_bytes).await);
                });
            }
            ClientRequest::SearchSessions {
                request_id,
                query,
                directory,
                include_tools,
                cursor,
            } => {
                // A scan must not delay input, cancellation or an approval.
                let app = h.app.clone();
                spawn_admitted(admission, async move {
                    reply.result(
                        app.search_sessions(
                            request_id,
                            &query,
                            directory.as_deref(),
                            include_tools,
                            cursor,
                        )
                        .await,
                    );
                });
            }
            ClientRequest::ListTurns { session_id } => {
                tracing::info!(session_id, "listing turns");
                reply.result(h.app.list_turns(&session_id).await);
            }
            ClientRequest::RefreshGitStatus { session_id } => {
                h.app.refresh_git_status(&session_id);
                reply.send(Vec::new());
            }
            ClientRequest::CostReport { session_id } => {
                // Off the loop: the report reads the session's log when a
                // turn holds its record.
                let app = h.app.clone();
                spawn_admitted(admission, async move {
                    reply.result(app.cost_report(&session_id).await);
                });
            }
            ClientRequest::RewindSession {
                session_id,
                message_id,
                expected_revision,
                restore,
            } => {
                h.rewind_session(reply, session_id, message_id, expected_revision, restore)
                    .await;
            }
            ClientRequest::RedoRestore { session_id } => {
                h.redo_restore(reply, session_id).await;
            }
            ClientRequest::ApplyChildChanges {
                session_id,
                spawn_id,
                action_id,
                paths,
                discard,
            } => {
                h.apply_child_changes(reply, session_id, spawn_id, action_id, paths, discard)
                    .await;
            }
            ClientRequest::ForkSession {
                session_id,
                message_id,
                expected_revision,
            } => {
                tracing::info!(session_id, message_id = ?message_id, "forking session");
                reply.result(
                    h.app
                        .fork_session(&session_id, message_id.as_deref(), expected_revision)
                        .await,
                );
            }
            ClientRequest::SetRunOptions {
                session_id,
                append_system_prompt,
                max_turns,
                on_ask,
                agent,
                permission_mode,
                child,
            } => {
                self.set_run_options(
                    reply,
                    session_id,
                    RunOptions {
                        append_system_prompt,
                        max_turns,
                        on_ask,
                        agent,
                        permission_mode,
                        child,
                    },
                )
                .await;
            }
            ClientRequest::AttachSession { session_id } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().attach(reply, session_id, None),
            ),
            ClientRequest::Subscribe {
                session_id,
                from_seq,
            } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().attach(reply, session_id, Some(from_seq)),
            ),
            ClientRequest::DetachSession { session_id } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().detach(reply, session_id),
            ),
            ClientRequest::CloseSession { session_id } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().close_session(reply, session_id),
            ),
            ClientRequest::DeleteSession { session_id } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().delete_session(reply, session_id),
            ),
            ClientRequest::ListCommands { session_id } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().list_commands(reply, session_id),
            ),

            // Permissions, the workspace and what the session can see.
            ClientRequest::ListPermissionModes {
                session_id,
                picker_id,
            } => h.list_permission_modes(reply, session_id, picker_id).await,
            ClientRequest::SetPermissionMode { session_id, mode } => {
                h.set_permission_mode(reply, session_id, mode).await;
            }
            ClientRequest::ReloadPermissions { session_id } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().reload_permissions(reply, session_id),
            ),
            ClientRequest::GetSettings { session_id, paths } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().get_settings(reply, session_id, paths),
            ),
            ClientRequest::SetSettings {
                session_id,
                changes,
                paths,
            } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().set_settings(reply, session_id, changes, paths),
            ),
            ClientRequest::TrustProject { session_id } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().trust_project(reply, session_id),
            ),
            ClientRequest::AddDir { session_id, path } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().add_dir(reply, session_id, path),
            ),
            ClientRequest::ListDirs { session_id } => self.in_lane(
                LaneKey::Session(session_id.clone()),
                admission,
                self.owned().list_dirs(reply, session_id),
            ),
            ClientRequest::GetPrompt { session_id, agent } => {
                tracing::info!(session_id, ?agent, "reporting the system prompt");
                reply.result(h.app.get_prompt(&session_id, agent).await);
            }

            // Agents, runs and jobs.
            ClientRequest::ListAgents { session_id } => {
                tracing::info!(session_id, "listing agents");
                reply.result(
                    h.app
                        .list_agents(&session_id)
                        .await
                        .map(|agents| vec![ServerEvent::AgentList { agents }]),
                );
            }
            ClientRequest::ListPipelines { session_id } => {
                tracing::info!(session_id, "listing pipelines");
                reply.result(
                    h.app
                        .list_pipelines(&session_id)
                        .await
                        .map(|pipelines| vec![ServerEvent::PipelineList { pipelines }]),
                );
            }
            ClientRequest::CancelAgent {
                session_id,
                child_session_id,
            } => h.cancel_agent(reply, session_id, child_session_id).await,
            ClientRequest::CancelMonitor {
                session_id,
                monitor_id,
            } => {
                tracing::info!(session_id, monitor_id, "cancelling a monitor");
                let h = self.owned();
                if let Err(error) = require_input_owner(&h.app, &h.attachments, &session_id).await {
                    reply.refused(error);
                    return Flow::Continue;
                }
                reply.result(
                    h.app
                        .cancel_monitor(&session_id, &monitor_id)
                        .await
                        .map(|_| Vec::new()),
                );
            }
            ClientRequest::CancelSwap { generation } => {
                tracing::info!(?generation, "cancelling the daemon swap");
                reply.result(h.app.cancel_swap(generation).map(|()| Vec::new()));
            }
            ClientRequest::ListRuns { session_id } => {
                tracing::info!(session_id, "listing runs");
                let runs = h.app.list_runs(&session_id).await;
                reply.result(Ok(vec![ServerEvent::RunList { runs }]));
            }
            ClientRequest::ListChildChanges {
                session_id,
                spawn_id,
            } => {
                tracing::info!(session_id, spawn_id, "listing a child's changes");
                let listed = h.app.list_child_changes(&session_id, &spawn_id).await;
                reply.result(listed.map(|changes| {
                    vec![ServerEvent::ChildChangesListed {
                        session_id,
                        spawn_id: changes.spawn_id,
                        workspace: changes.workspace,
                        files: changes.files,
                        skipped: changes.skipped,
                        truncated: changes.truncated,
                        applied: changes.applied,
                    }]
                }));
            }
            ClientRequest::ListJobs { session_id } => {
                tracing::info!(session_id, "listing jobs");
                let jobs = h.app.job_snapshot(&session_id);
                reply.result(Ok(vec![ServerEvent::JobList { session_id, jobs }]));
            }

            // Teams, all in this connection's team lane.
            ClientRequest::ListTeams { session_id } => self.in_lane(
                LaneKey::Teams,
                admission,
                self.owned().list_teams(reply, session_id),
            ),
            ClientRequest::CreateTeamFromTemplate {
                session_id,
                template,
                name,
                task,
            } => self.in_lane(
                LaneKey::Teams,
                admission,
                self.owned()
                    .create_team_from_template(reply, session_id, template, name, task),
            ),
            ClientRequest::AddTeamMember { team_id, member } => self.in_lane(
                LaneKey::Teams,
                admission,
                self.owned().add_team_member(reply, team_id, member),
            ),
            ClientRequest::DropTeamMember {
                team_id,
                member,
                preserve_context,
            } => self.in_lane(
                LaneKey::Teams,
                admission,
                self.owned()
                    .drop_team_member(reply, team_id, member, preserve_context),
            ),
            ClientRequest::AssignTeamMember {
                team_id,
                member,
                task,
            } => self.in_lane(
                LaneKey::Teams,
                admission,
                self.owned()
                    .assign_team_member(reply, team_id, member, task),
            ),
            ClientRequest::SendTeamMessage {
                team_id,
                to,
                kind,
                body,
            } => self.in_lane(
                LaneKey::Teams,
                admission,
                self.owned()
                    .send_team_message(reply, team_id, to, kind, body),
            ),

            // The daemon.
            ClientRequest::GetVersion => self.get_version(reply).await,
        }
        Flow::Continue
    }

    fn shutdown(&self, reply: ReplyTo) {
        tracing::info!("shutdown requested by client");
        reply.event(ServerEvent::Info {
            message: "shutting down".to_string(),
        });
        let _ = self.shutdown_tx.send(true);
    }

    async fn cancel_turn(&self, reply: ReplyTo, session_id: String) {
        tracing::info!(session_id, "cancel turn requested");
        // The slot stays held: the turn frees it when it finishes, so a
        // second cancel that arrives quickly never reaches a fresh turn.
        // `TurnCancelled` is a session-scoped event, broadcast so every
        // attached client sees the cancel, and it goes out before the turn
        // can end.
        match self.handler.app.cancel_turn(&session_id).await {
            Some(true) => {
                reply.send(Vec::new());
                tracing::info!(session_id, "cancel signal raised");
            }
            Some(false) => {
                reply.event(ServerEvent::TurnCancelled {
                    session_id: session_id.clone(),
                });
                tracing::info!(session_id, "cancel signal raised");
            }
            None => {
                tracing::debug!(session_id, "no active turn to cancel");
                reply.event(ServerEvent::Info {
                    message: "no active turn to cancel".to_string(),
                });
            }
        }
    }

    async fn open_session(
        &self,
        reply: ReplyTo,
        resume: Option<String>,
        provider: String,
        model: String,
        cwd: String,
        mut options: rb_engine::OpenOptions,
    ) {
        let Handler { app, attachments } = &self.handler;
        let client = attachments.lock().await.attach_client();
        options.origin = client.kind.into();
        // A session another client holds is that client's: this one may
        // watch it, not take it over. The connection's own session, opened
        // again, and a live one nobody holds (its owner gone, or not back yet
        // after a handoff) may be resumed.
        if let Some(id) = &resume {
            // A session that is closing is held by nobody once it closed.
            app.wait_closed(id).await;
        }
        // Clients of this connection's own process are not another client: a
        // client that execs itself may reconnect before its old connection
        // let go.
        let peer = attachments.lock().await.peer;
        if let Some(id) = &resume
            && let Some(bus) = app.get_bus(id).await
            && bus.clients_besides(peer) > 0
            && !attachments.lock().await.by_session.contains_key(id)
        {
            return reply.result(Err(anyhow::anyhow!(
                "session {id} is open in another client. Run `rustbucket attach {id}` to \
                 watch it, or close it there first"
            )));
        }
        let r = app
            .open_session_with(resume, provider, model, cwd, options)
            .await;
        // After OpenSession, auto-attach this connection to the new session's
        // bus so subsequent streamed events reach it.
        let mut opened = None;
        if let Ok(events) = &r
            && let Some(sid) = events.iter().find_map(|e| match e {
                ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            && let Ok(handle) = {
                // The session on show opened again: the attachment this
                // connection had goes first, or it would hold the session for
                // good and keep the input from the new one. Ids are unique
                // across buses, so one of a bus that is gone names nothing.
                let old = attachments.lock().await.by_session.get(&sid).copied();
                if let Some(old) = old {
                    app.detach_writer(&sid, old).await;
                }
                app.attach_as(&sid, reply.conn().clone(), client).await
            }
        {
            attachments
                .lock()
                .await
                .by_session
                .insert(sid.clone(), handle.client_id);
            app.claim_return(&sid, peer).await;
            // The first event of the stream, now that this client is on it.
            app.announce_init(&sid, self.build_id).await;
            opened = Some((sid, reply.conn().clone(), handle));
        }
        let Some((session_id, conn, handle)) = opened else {
            return reply.result(r);
        };
        let client_id = handle.client_id;
        app.reply_with_plugin_payloads(
            &session_id,
            handle,
            || reply.result(r),
            |event| push(&conn, event),
        );
        push(
            &conn,
            ServerEvent::RunList {
                runs: app.list_runs(&session_id).await,
            },
        );
        push_client_list(app, &conn, &session_id, client_id).await;
        // How the last daemon swap ended for the session, for a client
        // that opens it again after the swap.
        if let Some(event) = app.swap_outcome(&session_id) {
            push(&conn, ServerEvent::DaemonSwap { event });
        }
        if let Some(event) = app.update_notice() {
            push(&conn, ServerEvent::Update { event });
        }
    }

    async fn set_run_options(&self, reply: ReplyTo, session_id: String, options: RunOptions) {
        let Handler { app, attachments } = &self.handler;
        tracing::info!(
            session_id,
            max_turns = ?options.max_turns,
            on_ask = ?options.on_ask,
            agent = ?options.agent,
            permission_mode = ?options.permission_mode,
            child = options.child,
            "setting run options"
        );
        if let Err(e) = require_input_owner(app, attachments, &session_id).await {
            return reply.result(Err(e));
        }
        let RunOptions {
            append_system_prompt,
            max_turns,
            on_ask,
            agent,
            permission_mode,
            child,
        } = options;
        let answer = app
            .set_run_options(
                &session_id,
                append_system_prompt,
                max_turns,
                on_ask,
                agent,
                permission_mode,
                child,
            )
            .await;
        // The agent, the mode and the prompt, which the options complete, are
        // in the session's `init`, so it is told again: the last one a client
        // reads is what the model gets.
        if answer.is_ok() {
            app.announce_init(&session_id, self.build_id).await;
        }
        reply.result(answer);
    }

    async fn get_version(&self, reply: ReplyTo) {
        let app = &self.handler.app;
        let turns = app.running_turns();
        let (default_provider, default_model) = app.default_selection().await;
        reply.result(Ok(vec![ServerEvent::VersionInfo {
            version: self.build_id.to_string(),
            active_turns: Some(turns),
            attached_clients: Some(self.connections.load(Ordering::SeqCst)),
            protocol: Some(rb_ipc::PROTOCOL_VERSION),
            default_provider: Some(default_provider),
            default_model: Some(default_model),
            login_required: Some(app.login_required().await),
        }]));
    }
}

#[cfg(test)]
mod owner_tests {
    use super::*;

    // What stops a swap's wait passes the drain's fence, and what is the
    // owner's alone is refused for a process the daemon started.
    #[test]
    fn the_fence_passes_the_cancels_and_daemon_processes_get_no_owner_requests() {
        let cancels = [
            ClientRequest::CancelAgent {
                session_id: "s".into(),
                child_session_id: "c".into(),
            },
            ClientRequest::CancelMonitor {
                session_id: "s".into(),
                monitor_id: "m".into(),
            },
            ClientRequest::CancelSwap { generation: None },
        ];
        for request in &cancels {
            assert!(passes_handoff_fence(request), "{request:?}");
        }
        assert!(refused_from_daemon_process(&cancels[2]).is_some());
        assert!(refused_from_daemon_process(&cancels[0]).is_none());
        let grant = |enabled| ClientRequest::SetSelfDev {
            session_id: "s".into(),
            enabled,
        };
        assert!(refused_from_daemon_process(&grant(true)).is_some());
        assert!(
            refused_from_daemon_process(&grant(false)).is_none(),
            "giving rights up is anyone's"
        );
    }
}
