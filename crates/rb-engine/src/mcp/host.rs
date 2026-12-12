//! A session's tools, served to MCP clients.
//!
//! Any MCP client can use a live session's tools under the session's own
//! permission policy: `rustbucket mcp serve` is the stdio entry, and an agent backend
//! that runs its own loop reaches the same calls over its control channel.
//! A call runs as the turn loop runs one: the gate judges it, the hooks fire
//! around it, and its output is capped. What differs is the answer to a call
//! that asks. No turn is paused: the MCP request stays open while the
//! session's attached clients are shown an ordinary approval, and the call
//! ends with their answer. With no client attached, or in a session set to
//! deny what would ask, the call is refused with the reason, which the
//! calling model reads.
//!
//! A call whose `tool_use` id is open in the session's transcript records its
//! result there, so the transcript the model reads and the one the user sees
//! agree. Any other call leaves the transcript alone and tells the session's
//! clients in a notice.

use crate::{ContextFor, Engine, TurnContext, bus};
use anyhow::{Result, anyhow};
use rb_agent::executor::Judgement;
use rb_agent::hooks::Hooks;
use rb_agent::host::{PendingApproval, SessionHandle};
use rb_agent::session::transcript::open_tool_calls;
use rb_agent::turn::{AskPolicy, EventSink, TurnSetup};
use rb_agent::turn::{TurnMeta, tool_executor};
use rb_ipc::{ApprovalDecision, ApprovalScope, GrantBreadth, ServerEvent};
use rb_mcp::server::{BindingId, CallCtx, CallFailure, ProgressSink, ToolHost};
use rb_schema::approval::BatchApprovalItem;
use rb_schema::approval::no_approver_message;
use rb_schema::hook::{ApprovalResolvedCtx, ApprovalResolvedItem};
use rb_schema::tool::ToolDescriptor;
use rb_tools::Tool;
use rb_tools::scope::ScopeNeed;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

/// The tools that read or stop a background job. A served call starts none,
/// so they have nothing to act on.
const JOB_TOOLS: [&str; 2] = ["job_output", "job_kill"];

/// A served call has no turn that steers it or children of its own, so the
/// wait tool would only park an MCP request until its timeout.
const WAIT_TOOL: &str = "wait";

/// One call of an MCP client.
pub struct ServedCall {
    pub name: String,
    /// A JSON object, or null for none.
    pub arguments: serde_json::Value,
    /// The `tool_use` of the session's transcript the call answers, when the
    /// client knew it.
    pub tool_use_id: Option<String>,
}

/// How a served call ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServedEnd {
    /// It ran, or was refused with a reason the caller reads.
    Done {
        text: String,
        is_error: bool,
        /// The pictures the call returned.
        images: Vec<rb_tools::ToolImage>,
    },
    /// The session serves no tool of that name.
    UnknownTool,
    /// The arguments are not a JSON object.
    BadArguments(String),
}

/// The bytes of the pictures a served call stored, for the MCP client. One
/// whose blob cannot be read is left out: the call's result already names it.
async fn served_images(
    blob_dir: &std::path::Path,
    images: Vec<rb_schema::transcript::ImageRef>,
) -> Vec<rb_tools::ToolImage> {
    if images.is_empty() {
        return Vec::new();
    }
    let store = rb_agent::session::blobs::BlobStore::new(blob_dir);
    tokio::task::spawn_blocking(move || {
        images
            .into_iter()
            .filter_map(|image| {
                let data = store.get(&image.hash).ok()?;
                Some(rb_tools::ToolImage {
                    name: image.name,
                    media_type: image.media_type,
                    data,
                })
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

pub(crate) use crate::approvals::standalone::StandaloneApprovals as ServedApprovals;

/// Tells the MCP clients of a session that the tools it serves may have
/// changed: the value of its watch moves with each change.
#[derive(Default)]
pub(crate) struct ServedChanges {
    by_session: std::sync::Mutex<HashMap<String, tokio::sync::watch::Sender<u64>>>,
}

impl ServedChanges {
    fn sender(&self, session_id: &str) -> tokio::sync::watch::Sender<u64> {
        self.by_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_string())
            .or_insert_with(|| tokio::sync::watch::channel(0).0)
            .clone()
    }

    /// The tools of `session_id` may be different now.
    pub(crate) fn changed(&self, session_id: &str) {
        let sender = self
            .by_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned();
        if let Some(sender) = sender {
            sender.send_modify(|count| *count += 1);
        }
    }

    /// The session closed: its clients' watches end.
    pub(crate) fn forget(&self, session_id: &str) {
        self.by_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }
}

impl Engine {
    /// A [`ToolHost`] over the engine's sessions, for the MCP server: the
    /// binding names the session.
    pub fn tool_host(self: &Arc<Self>) -> EngineToolHost {
        EngineToolHost {
            engine: self.clone(),
        }
    }

    /// The tools `session_id` serves to an MCP client: the tools a turn of
    /// the session gets, but not the ones its own MCP servers add, which the
    /// client can reach itself, and not the ones that need the turn loop or
    /// that start work for the session's model to hear of later (background
    /// jobs, background agents, monitors). `rb.opt.mcp.serve.tools` narrows
    /// them further.
    ///
    /// Does not wait for a turn that runs in the session.
    pub async fn list_served_tools(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<Vec<ToolDescriptor>> {
        let (_, setup) = self
            .served_setup(session_id, CancellationToken::new(), ContextFor::ServedList)
            .await?;
        Ok(setup
            .tools
            .iter()
            .map(|(_, tool)| tool.descriptor().clone())
            .collect())
    }

    /// A watch that moves each time the tools `session_id` serves may have
    /// changed, as `/reload` can do. It ends when the session closes.
    pub fn watch_served_tools(&self, session_id: &str) -> tokio::sync::watch::Receiver<u64> {
        self.served_changes.sender(session_id).subscribe()
    }

    /// The setup of a turn for `session_id` with only the served tools, and
    /// the context it was built from.
    async fn served_setup(
        self: &Arc<Self>,
        session_id: &str,
        cancel: CancellationToken,
        purpose: ContextFor,
    ) -> Result<(TurnContext, TurnSetup)> {
        let context = self.resolve_context(session_id, purpose).await?;
        // The caller is not the session's model, so nothing a call starts may
        // report to the model: no background agents or monitors here, and no
        // job registry in `call_served_tool`.
        let mut setup = self.top_level_setup(&context, session_id, cancel, false);
        let allowed = context
            .runtime
            .host
            .configured_mcp(crate::config::McpConfig::default())
            .serve_tools;
        setup.tools = setup
            .tools
            .iter()
            .map(|(_, tool)| tool.clone())
            // Durable development is explicitly invoked, not advertised in every
            // model prompt. IPC and Lua still use this same permission gate.
            .chain(crate::development::integration::tools(&self.development))
            .filter(|tool| {
                let name = &tool.descriptor().name;
                name != crate::modes::exit_plan::EXIT_PLAN_TOOL
                    && name != WAIT_TOOL
                    && !JOB_TOOLS.contains(&name.as_str())
                    && allowed
                        .as_ref()
                        .is_none_or(|list| list.iter().any(|allowed| allowed == name))
            })
            .collect();
        Ok((context, setup))
    }

    /// Run one call of an MCP client in `session_id`. Resolves when the call
    /// ends, which can be long: a call that asks waits for an attached client
    /// to answer. `progress` hears what the call is waiting for, and `cancel`
    /// stops it, the wait and a running tool alike.
    pub async fn call_served_tool(
        self: &Arc<Self>,
        session_id: &str,
        call: ServedCall,
        cancel: CancellationToken,
        progress: ProgressSink,
    ) -> Result<ServedEnd> {
        let operation = self.admit_operation()?;
        let ServedCall {
            name,
            arguments,
            tool_use_id,
        } = call;
        let input = match arguments {
            serde_json::Value::Null => serde_json::json!({}),
            object @ serde_json::Value::Object(_) => object,
            other => {
                return Ok(ServedEnd::BadArguments(format!(
                    "tool arguments must be a JSON object, got {other}"
                )));
            }
        };
        let (context, setup) = self
            .served_setup(session_id, cancel.clone(), ContextFor::Served)
            .await?;
        let Some(tool) = setup.tools.get(&name).cloned() else {
            return Ok(ServedEnd::UnknownTool);
        };
        let bus = self
            .get_bus(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let (events, sink) = bus_sink(&bus, context.hooks.clone());
        let options = self.lead_turn_options(
            session_id,
            &context,
            TurnMeta {
                turn_id: format!("mcp-{}", uuid::Uuid::new_v4()),
                ..TurnMeta::default()
            },
        );
        let executor = tool_executor(
            &setup,
            context.log.as_ref(),
            &sink,
            &options,
            &context.workspace_roots,
        );
        let record_result = tool_use_id.is_some();
        let id = tool_use_id.unwrap_or_else(|| format!("mcp_{}", uuid::Uuid::new_v4().simple()));

        let policy_key = setup.policy_key();
        let judged = executor.judge(session_id, &id, &name, &input).await;
        let mut reviewed = None;
        let review_host = setup.state.get::<rb_agent::auto::AutoReviewHandle>();
        let mode = setup.current_mode();
        let review_config = review_host.and_then(|host| host.0.config(&mode));
        let circuit = setup
            .state
            .get::<rb_agent::auto::AutoCircuit>()
            .cloned()
            .unwrap_or_default();
        // Where an eligible call goes, decided once from one snapshot: a
        // steer, the denial limit, the open circuit, or a review. The match
        // below branches on this alone and checks nothing again, so a probe
        // the circuit hands out always reaches the review that settles it,
        // and the admission frees it on any path that does not.
        enum Route {
            Steered,
            DenialLimit,
            Skip(rb_agent::auto::CircuitGate),
            Review,
            Other,
        }
        let mut admission = None;
        let route = match (&judged, review_config.as_ref()) {
            (Judgement::Ask(ask), Some(config)) if ask.eligible_for_auto_review() => {
                if context.steer.queue.has_steers() {
                    Route::Steered
                } else if circuit.0.lock().unwrap().denial_exhausted(config) {
                    Route::DenialLimit
                } else {
                    let admitted =
                        circuit.admit(config.max_provider_failures, tokio::time::Instant::now());
                    match admitted.gate {
                        gate @ rb_agent::auto::CircuitGate::Open { .. } => Route::Skip(gate),
                        _ => {
                            admission = Some(admitted);
                            Route::Review
                        }
                    }
                }
            }
            _ => Route::Other,
        };
        let judged = match judged {
            Judgement::Ask(_) if matches!(route, Route::Steered) => Judgement::Refuse {
                reason: rb_agent::auto::CHANGED_GUIDANCE.into(),
            },
            Judgement::Ask(_) if matches!(route, Route::DenialLimit) => {
                let host = review_host.unwrap();
                let config = review_config.as_ref().unwrap();
                host.0
                    .audit(&rb_agent::auto::AutoAuditRecord::skipped(
                        &id,
                        session_id,
                        &options.turn.turn_id,
                        rb_agent::auto::AuditScope::ServedMcp,
                        &name,
                        config,
                        rb_agent::auto::ReviewReason::DenialLimit,
                    ))
                    .await?;
                Judgement::Refuse {
                    reason: rb_agent::auto::ReviewReason::DenialLimit.message().into(),
                }
            }
            Judgement::Ask(mut ask) if matches!(route, Route::Skip(_)) => {
                let Route::Skip(gate) = route else {
                    unreachable!("the guard matched a skip")
                };
                let host = review_host.unwrap();
                let config = review_config.as_ref().unwrap();
                let detail = circuit.skip_detail(gate);
                let audit = rb_agent::auto::AutoAuditRecord::skipped(
                    &id,
                    session_id,
                    &options.turn.turn_id,
                    rb_agent::auto::AuditScope::ServedMcp,
                    &name,
                    config,
                    rb_agent::auto::ReviewReason::ProviderUnavailable,
                )
                .with_detail(detail);
                host.0.audit(&audit).await?;
                audit.annotate(&mut ask);
                Judgement::Ask(ask)
            }
            Judgement::Ask(ask) if matches!(route, Route::Review) => {
                let host = review_host.unwrap();
                let config = review_config.as_ref().unwrap();
                let authority = setup
                    .state
                    .get::<rb_agent::auto::AutoAuthority>()
                    .cloned()
                    .unwrap_or_default();
                // Only an idle root may refresh its authority from the record.
                // Active turns publish delivered inputs without taking this lock.
                let mut review_context = rb_agent::auto::ReviewContext::default();
                if let Ok(record) = context.session.try_lock() {
                    authority.publish(&record);
                    review_context = rb_agent::auto::ReviewContext::from_session(
                        &record,
                        config.recent_calls as usize,
                        &[],
                        // A served call runs no program of the session's, so
                        // it never marks the writes it was told about.
                        setup
                            .state
                            .get::<rb_agent::auto::WritesSeenThrough>()
                            .map_or(0, |seen| seen.through(record.messages.len())),
                    );
                }
                let intent = authority.snapshot();
                let report = rb_agent::auto::review_configured(
                    host,
                    config,
                    &intent,
                    &review_context,
                    &name,
                    &input,
                    &cancel,
                )
                .await;
                // Provider health settles at once for every review, before
                // anything below can return early: a probe always ends here.
                let change = circuit.settle(
                    admission.take().expect("a reviewed call was admitted"),
                    &report,
                    config.max_provider_failures,
                    tokio::time::Instant::now(),
                );
                for notice in circuit.notices(&report, config, change) {
                    sink.send(rb_schema::event::TurnEvent::AutoReviewNotice { notice });
                }
                let proof = rb_agent::auto::ReviewedCall {
                    host: host.clone(),
                    authority,
                    intent,
                    mode: mode.clone(),
                    revision: setup.auth_revision(),
                    config: config.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    reviewer: report
                        .provider
                        .as_ref()
                        .zip(report.model.as_ref())
                        .map(|(provider, model)| format!("{provider}/{model}")),
                };
                let fresh = executor.judge(session_id, &id, &name, &input).await;
                let current =
                    proof.current(&setup.current_mode(), setup.auth_revision(), &name, &input)
                        && setup.policy_key() == policy_key
                        && !cancel.is_cancelled()
                        && !context.steer.queue.has_steers();
                let checkpoint = if matches!(
                    &fresh,
                    Judgement::Ask(fresh) if current && fresh == &ask
                ) {
                    rb_agent::auto::AuditCheckpoint::Applied
                } else {
                    rb_agent::auto::AuditCheckpoint::Changed
                };
                let audit = rb_agent::auto::AutoAuditRecord::reviewed(
                    &id,
                    session_id,
                    &options.turn.turn_id,
                    rb_agent::auto::AuditScope::ServedMcp,
                    &name,
                    config,
                    &report,
                    checkpoint,
                );
                host.0.audit(&audit).await?;
                self.book_served_review_usage(&context.session, &report, &operation)
                    .await?;
                let guidance_changed =
                    context.steer.queue.has_steers() || proof.authority.snapshot() != proof.intent;
                let result = match fresh {
                    Judgement::Ask(ref fresh)
                        if guidance_changed && fresh.eligible_for_auto_review() =>
                    {
                        Judgement::Refuse {
                            reason: rb_agent::auto::CHANGED_GUIDANCE.into(),
                        }
                    }
                    Judgement::Run { .. } if guidance_changed => Judgement::Refuse {
                        reason: rb_agent::auto::CHANGED_GUIDANCE.into(),
                    },
                    Judgement::Ask(fresh) if current && fresh == ask => match report.verdict {
                        rb_agent::auto::Review::Allow => {
                            reviewed = Some(proof);
                            Judgement::Run {
                                settled: fresh.settled,
                                // The reviewer allowed what the gate asked
                                // about: the mode's repo-program setting
                                // stands for the run.
                                repo_programs_off: false,
                            }
                        }
                        rb_agent::auto::Review::Deny => Judgement::Refuse {
                            reason: report.denial_reason(),
                        },
                        rb_agent::auto::Review::Unavailable | rb_agent::auto::Review::Defer => {
                            let mut fresh = fresh;
                            audit.annotate(&mut fresh);
                            Judgement::Ask(fresh)
                        }
                    },
                    Judgement::Ask(mut fresh) => {
                        audit.annotate(&mut fresh);
                        Judgement::Ask(fresh)
                    }
                    other => other,
                };
                {
                    let mut budget = circuit.0.lock().unwrap();
                    // Denials count only for a verdict that applied.
                    if checkpoint == rb_agent::auto::AuditCheckpoint::Applied {
                        budget.record(report.verdict);
                    }
                }
                result
            }
            Judgement::Ask(mut ask) if review_config.is_some() => {
                let reason = if ask.eligible_for_auto_review() {
                    rb_agent::auto::ReviewReason::CheckpointChanged
                } else {
                    rb_agent::auto::ReviewReason::ExplicitCheckpoint
                };
                let audit = rb_agent::auto::AutoAuditRecord::skipped(
                    &id,
                    session_id,
                    &options.turn.turn_id,
                    rb_agent::auto::AuditScope::ServedMcp,
                    &name,
                    review_config.as_ref().unwrap(),
                    reason,
                );
                review_host.unwrap().0.audit(&audit).await?;
                audit.annotate(&mut ask);
                Judgement::Ask(ask)
            }
            other => other,
        };
        let refused_or_settled = match judged {
            Judgement::Run {
                settled,
                repo_programs_off,
            } => Ok((settled, false, repo_programs_off)),
            Judgement::Refuse { reason } => Err(reason),
            Judgement::Ask(ask) => match context.ask {
                AskPolicy::Allow if review_config.is_some() => Err(ask
                    .reason
                    .unwrap_or_else(|| "Auto review deferred: explicit approval required".into())),
                AskPolicy::Allow if ask.checkpoint.is_some() => {
                    Err(rb_schema::approval::checkpoint_refusal(
                        ask.checkpoint.as_deref().unwrap_or_default(),
                        ask.reason.as_deref(),
                    ))
                }
                AskPolicy::Allow => Ok((ask.settled, false, false)),
                AskPolicy::Deny => Err(no_approver_message(ask.reason.as_deref())),
                AskPolicy::Pause => {
                    self.ask_served(
                        &context, session_id, &bus, &events, &tool, &id, &input, ask, &cancel,
                        &progress,
                    )
                    .await
                }
            },
        };
        let (output, is_error, display, input, modified_by, images) = match refused_or_settled {
            Err(reason) => (reason, true, None, input, Vec::new(), Vec::new()),
            Ok((settled, approved, repo_programs_off)) => {
                let result = executor
                    .run_detached(
                        session_id,
                        &id,
                        &name,
                        &input,
                        &settled,
                        repo_programs_off,
                        approved,
                        (!approved).then_some(policy_key.as_str()),
                        reviewed.as_ref(),
                    )
                    .await;
                (
                    result.output,
                    result.is_error,
                    result.display,
                    result.input,
                    result.modified_by,
                    result.images,
                )
            }
        };

        // A call that answers a tool use the transcript holds is recorded
        // under its id. Any other leaves no trace there, and the clients are
        // told.
        let session = if record_result {
            Some(tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(anyhow!("served call cancelled before transcript result could be recorded")),
                session = context.session.lock() => session,
            })
        } else {
            None
        };
        if let Some(mut session) = session
            && open_tool_calls(&session.messages)
                .iter()
                .any(|open| open.id == id)
        {
            rb_agent::executor::record_tool_result(
                &mut session,
                context.log.as_ref(),
                &sink,
                &id,
                &name,
                &input,
                output.clone(),
                is_error,
                display,
                modified_by,
                images.clone(),
            )
            .await?;
        } else {
            let outcome = if is_error { " (failed)" } else { "" };
            bus.send(ServerEvent::Info {
                message: format!("An MCP client called {name}{outcome}."),
            });
        }
        // The client gets the pictures as ingest left them: what the session
        // would send a model, never the original.
        let images = served_images(&context.blob_dir, images).await;
        Ok(ServedEnd::Done {
            text: output,
            is_error,
            images,
        })
    }

    async fn book_served_review_usage(
        self: &Arc<Self>,
        session: &SessionHandle,
        report: &rb_agent::auto::ReviewReport,
        operation: &crate::handoff::Operation,
    ) -> Result<()> {
        let Some(usage) = report.usage.clone() else {
            return Ok(());
        };
        if let Ok(record) = session.clone().try_lock_owned() {
            return self
                .persist_served_review_usage(session, record, &usage)
                .await;
        }
        // A turn owns the record until it ends. Accounting must neither block
        // the served reply nor escape the handoff's admitted-work fence.
        let operation = operation.child();
        let app = self.clone();
        let session = session.clone();
        tokio::spawn(operation.run(async move {
            let record = session.clone().lock_owned().await;
            if let Err(error) = app
                .persist_served_review_usage(&session, record, &usage)
                .await
            {
                tracing::warn!(%error, "could not persist deferred Auto review usage");
            }
        }));
        Ok(())
    }

    async fn persist_served_review_usage(
        &self,
        session: &SessionHandle,
        mut record: tokio::sync::OwnedMutexGuard<rb_agent::session::SessionRecord>,
        usage: &rb_agent::auto::ReviewUsage,
    ) -> Result<()> {
        // Keep close from releasing the log between the live check and save.
        let sessions = self.sessions.records().await;
        if !sessions
            .get(&record.id)
            .is_some_and(|live| Arc::ptr_eq(live, session))
        {
            return Ok(());
        }
        record.book_response(&usage.provider, &usage.model, &usage.pricing, &usage.usage);
        self.store.save_durable(&record).await
    }

    /// Show the session's clients the approval a served call needs, and wait
    /// for the answer. `Ok` is what the call may use outside the workspace
    /// and that it was approved, `Err` the result the call ends with.
    #[allow(clippy::too_many_arguments)]
    async fn ask_served(
        &self,
        context: &TurnContext,
        session_id: &str,
        bus: &Arc<bus::SessionBus>,
        events: &UnboundedSender<ServerEvent>,
        tool: &Arc<dyn Tool>,
        id: &str,
        input: &serde_json::Value,
        ask: rb_tools::AskInfo,
        cancel: &CancellationToken,
        progress: &ProgressSink,
    ) -> std::result::Result<(Vec<ScopeNeed>, bool, bool), String> {
        let session_id = session_id.to_string();
        let name = tool.descriptor().name.clone();
        if bus.writer_count() == 0 {
            return Err(no_approver_message(ask.reason.as_deref()));
        }
        let approval_id = uuid::Uuid::new_v4().to_string();
        let item = BatchApprovalItem {
            tool_use_id: Some(id.to_string()),
            grants: rb_tools::permissions::PermissionEngine::approval_grants(
                &rb_tools::permissions::ToolName::from_str(&name),
                input,
                &context.cwd,
                ask.tool_asked,
                &ask.scope,
                ask.standing,
            ),
            cwd: None,
            approval_id: approval_id.clone(),
            tool_name: name.clone(),
            args: input.clone(),
            reason: ask
                .reason
                .clone()
                .unwrap_or_else(|| "approval required".to_string()),
            mode: context.mode.clone(),
            matched_rules: ask.matched_rules.clone(),
            has_preview: false,
            preview: None,
            choices: tool.approval_choices(),
            editable: None,
            served: true,
            auto_review: ask.auto_review.as_deref().cloned(),
        };
        let pending = PendingApproval {
            session_id: session_id.clone(),
            standing: ask.standing,
            tool_use_id: id.to_string(),
            tool_name: name.clone(),
            args: input.clone(),
            tool_asked: ask.tool_asked,
            scope: ask.scope.clone(),
            settled: ask.settled.clone(),
            turn: None,
        };
        self.announce_approval_pending(&session_id, &[(id.to_string(), item.clone())])
            .await;
        progress(format!("waiting for approval of {name}"));
        let decision = self
            .wait_standalone_approval(&session_id, item, cancel)
            .await?;
        context
            .hooks
            .approval_resolved(&ApprovalResolvedCtx {
                session_id: session_id.clone(),
                items: vec![ApprovalResolvedItem {
                    tool_use_id: id.to_string(),
                    decision: if decision.approved {
                        "approved"
                    } else {
                        "denied"
                    }
                    .to_string(),
                    scope: match decision.scope {
                        ApprovalScope::Session => "session",
                        ApprovalScope::Project => "project",
                        ApprovalScope::Once => "once",
                    }
                    .to_string(),
                }],
            })
            .await;
        if !decision.approved {
            return Err(if pending.scope.is_empty() {
                crate::approvals::denied_tool_result(decision.reason.as_deref())
            } else {
                rb_agent::path_scope::declined(&pending.scope, decision.reason.as_deref())
            });
        }
        if decision.scope != ApprovalScope::Once {
            let runtime = self.get_runtime(&session_id).await;
            if let Some(runtime) = runtime {
                self.apply_answers(
                    &session_id,
                    &context.session,
                    &runtime.engine,
                    &[(
                        pending.clone(),
                        decision.scope,
                        // A client that names no breadth takes the pattern
                        // the card offered.
                        decision.grant.unwrap_or(GrantBreadth::Prefix),
                    )],
                    &context.cwd,
                    events,
                )
                .await;
            }
        }
        // The user approved the call: the mode's repo-program setting
        // stands for the run.
        Ok((pending.settled, true, false))
    }

    /// Drop from `decisions` the ones that answer no approval `session_id`
    /// waits on. A card for a served call that ended before its answer (the
    /// client cancelled it) stays on screen, and its answer goes with the
    /// ones for calls that wait. Nothing is left to answer for it.
    pub async fn retain_pending_decisions(
        &self,
        session_id: &str,
        decisions: &mut HashMap<String, ApprovalDecision>,
    ) {
        let pending = self.pending_approvals.lock().await;
        decisions.retain(|id, _| {
            pending
                .get(id)
                .is_some_and(|pending| pending.session_id == session_id)
        });
    }
}

/// A sink for the events a served call produces, which go to the session's
/// clients as the events of a turn do. The sender is for what also takes a
/// raw channel.
fn bus_sink(
    bus: &Arc<bus::SessionBus>,
    hooks: Arc<dyn Hooks>,
) -> (UnboundedSender<ServerEvent>, EventSink) {
    let (events, mut queue) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
    let bus = bus.clone();
    tokio::spawn(async move {
        while let Some(event) = queue.recv().await {
            bus.send(event);
        }
    });
    let sink = EventSink::from(events.clone()).with_hooks(hooks);
    (events, sink)
}

/// The engine's sessions as the tools an MCP server serves. The binding is
/// the session id.
#[derive(Clone)]
pub struct EngineToolHost {
    engine: Arc<Engine>,
}

#[async_trait::async_trait]
impl ToolHost for EngineToolHost {
    async fn list_tools(&self, binding: &BindingId) -> Result<Vec<ToolDescriptor>, String> {
        self.engine
            .list_served_tools(&binding.0)
            .await
            .map_err(|e| format!("{e:#}"))
    }

    fn tools_changed(&self, binding: &BindingId) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.engine.watch_served_tools(&binding.0))
    }

    async fn call_tool(
        &self,
        binding: &BindingId,
        name: &str,
        arguments: serde_json::Value,
        ctx: CallCtx,
    ) -> Result<rb_tools::ToolOutput, CallFailure> {
        let call = ServedCall {
            name: name.to_string(),
            arguments,
            tool_use_id: ctx.tool_use_id,
        };
        match self
            .engine
            .call_served_tool(&binding.0, call, ctx.cancel, ctx.progress)
            .await
        {
            Ok(ServedEnd::Done {
                text,
                is_error,
                images,
            }) => Ok(rb_tools::ToolOutput {
                text,
                is_error,
                display: None,
                images,
                stop_turn: false,
                park: false,
            }),
            Ok(ServedEnd::UnknownTool) => Err(CallFailure::UnknownTool),
            Ok(ServedEnd::BadArguments(why)) => Err(CallFailure::BadArguments(why)),
            Err(e) => Err(CallFailure::Failed(format!("{e:#}"))),
        }
    }
}
