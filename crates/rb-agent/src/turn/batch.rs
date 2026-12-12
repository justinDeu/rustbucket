//! The tool calls of one reply as a batch: judge them against the permission
//! policy, then run all, deny all, or ask.

use super::edit::editable_input;
use super::malformed::TRUNCATED_TOOL_ARGS_MESSAGE;
use super::options::{ApprovalRequest, AskCall, AskPolicy, HeldCall, RunTurnOptions, TurnSetup};
use super::record::record_tool_error;
use crate::executor::{Call, ToolExecutor};
use crate::host::{PausedTurn, PendingApproval};
use crate::session::SessionRecord;
use crate::tool_facts::{call_descriptor, category_label, invalid_input};
use anyhow::Result;
use rb_schema::approval::{BatchApprovalItem, HeldToolInfo};
use rb_schema::event::TurnEvent;
use rb_schema::hook::{ApprovalItemCtx, ApprovalRequestCtx, ApprovalVerdict, HookEvent};
use rb_tools::scope::ScopeNeed;
use rb_tools::{AskInfo, GateCall, GateContext, GateDecision};
use uuid::Uuid;

/// Result body for a call that never ran because another call of its batch
/// was denied.
const BATCH_DENIED_TOOL_RESULT: &str =
    "Tool call cancelled: another tool in the same batch was denied.";

/// Run the batch of `tool_uses` from the reply just saved. Every call that
/// does not wait for approval gets its result here. Returns the approval
/// request the batch waits on, if it does.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_batch(
    session: &mut SessionRecord,
    runner: &ToolExecutor<'_>,
    setup: &TurnSetup,
    options: &RunTurnOptions,
    tool_uses: Vec<(String, String, serde_json::Value)>,
    ids_with_preview: &std::collections::HashMap<String, rb_schema::approval::ApprovalPreview>,
) -> Result<Option<ApprovalRequest>> {
    let tools = runner.tools;
    let store = runner.store;
    let sink = runner.sink;
    let cwd = runner.cwd;
    let policy_key = setup.policy_key();
    let permission_mode = setup.current_mode();
    let permission_mode = permission_mode.as_str();

    if let Some(authority) = setup.state.get::<crate::auto::AutoAuthority>() {
        authority.publish(session);
    }
    let review_host = setup.state.get::<crate::auto::AutoReviewHandle>();
    // The provider circuit is the session's, shared with its served calls,
    // so it outlives this run: a turn and an answered card start no fresh
    // one. A host that keeps none gets one for this batch alone.
    let circuit = setup
        .state
        .get::<crate::auto::AutoCircuit>()
        .cloned()
        .unwrap_or_default();
    let review_config = review_host.and_then(|host| host.0.config(permission_mode));
    let mut approval_request: Option<ApprovalRequest> = None;

    // ── Phase 1: evaluate permissions for every call ────────────
    //
    // Parallel tool_use batches are atomic: either every tool runs
    // or none do. We evaluate permissions for ALL tools before
    // executing any, then apply batch semantics:
    //   - any Deny → reject the entire batch
    //   - any Ask → prompt for all Ask tools, run nothing
    //   - all Allow → execute everything
    enum PermissionOutcome {
        Allow {
            id: String,
            name: String,
            input: serde_json::Value,
            /// Directories outside the workspace the policy allowed for
            /// this call. The run opens exactly these.
            settled: Vec<ScopeNeed>,
            /// The gate proved the shell line read-only: repo programs are
            /// off for the run.
            repo_programs_off: bool,
            reviewed: Option<Box<crate::auto::ReviewedCall>>,
        },
        Deny {
            id: String,
            name: String,
            input: serde_json::Value,
            reason: String,
        },
        Ask {
            id: String,
            name: String,
            input: serde_json::Value,
            ask: AskInfo,
        },
        Error {
            id: String,
            name: String,
            input: serde_json::Value,
            reason: String,
        },
    }

    impl PermissionOutcome {
        fn call(self) -> (String, String, serde_json::Value) {
            match self {
                Self::Allow {
                    id, name, input, ..
                }
                | Self::Deny {
                    id, name, input, ..
                }
                | Self::Ask {
                    id, name, input, ..
                }
                | Self::Error {
                    id, name, input, ..
                } => (id, name, input),
            }
        }
    }

    /// One judged call's place in the batch, once no review is pending for
    /// it: the turn's ask policy decides what an Ask becomes.
    fn settle(
        judged: Result<GateDecision>,
        reviewed: Option<Box<crate::auto::ReviewedCall>>,
        id: String,
        name: String,
        input: serde_json::Value,
        policy: &AskPolicy,
        review_enabled: bool,
    ) -> PermissionOutcome {
        match judged {
            Ok(GateDecision::Allow {
                settled,
                repo_programs_off,
            }) => PermissionOutcome::Allow {
                id,
                name,
                input,
                settled,
                repo_programs_off,
                reviewed,
            },
            Ok(GateDecision::Deny { reason }) => PermissionOutcome::Deny {
                id,
                name,
                input,
                reason,
            },
            Ok(GateDecision::Ask(ask)) => match policy {
                AskPolicy::Pause => PermissionOutcome::Ask {
                    id,
                    name,
                    input,
                    ask,
                },
                AskPolicy::Deny => PermissionOutcome::Deny {
                    reason: rb_schema::approval::no_approver_message(ask.reason.as_deref()),
                    id,
                    name,
                    input,
                },
                AskPolicy::Allow if review_enabled => PermissionOutcome::Deny {
                    reason: ask.reason.unwrap_or_else(|| {
                        "Auto review deferred: explicit approval required".into()
                    }),
                    id,
                    name,
                    input,
                },
                // `--on-ask allow` answers what the user chose to let run.
                // A checkpoint asks the user every time: it is denied.
                AskPolicy::Allow if ask.checkpoint.is_some() => PermissionOutcome::Deny {
                    reason: rb_schema::approval::checkpoint_refusal(
                        ask.checkpoint.as_deref().unwrap_or_default(),
                        ask.reason.as_deref(),
                    ),
                    id,
                    name,
                    input,
                },
                AskPolicy::Allow => PermissionOutcome::Allow {
                    settled: ask.settled,
                    repo_programs_off: false,
                    reviewed: None,
                    id,
                    name,
                    input,
                },
            },
            Err(e) => PermissionOutcome::Error {
                reason: e.to_string(),
                id,
                name,
                input,
            },
        }
    }

    /// A call the reviewer will judge once the whole batch is classified.
    /// Reviews run together after the loop; everything here is the evidence
    /// the proof must still describe when the reviewer answers.
    struct PendingReview {
        host: crate::auto::AutoReviewHandle,
        id: String,
        name: String,
        input: serde_json::Value,
        ask: AskInfo,
        config: rb_schema::auto_review::AutoReviewConfig,
        authority: crate::auto::AutoAuthority,
        intent: Vec<String>,
        /// What the circuit let through, with the probe when this call is
        /// one. Dropped unsettled, it frees the probe.
        admission: crate::auto::Admission,
    }

    let mut guidance_changed = false;
    // `None` marks a slot whose review is still pending below.
    let mut outcomes: Vec<Option<PermissionOutcome>> = Vec::new();
    let mut pending: Vec<(usize, PendingReview)> = Vec::new();
    // One snapshot of the session, shared by every review of this batch: the
    // calls being judged are not in the transcript yet.
    let batch_writes: Vec<String> = tool_uses
        .iter()
        .flat_map(|(_, name, input)| crate::auto::written_paths(name, input))
        .collect();
    let review_context = crate::auto::ReviewContext::from_session(
        session,
        review_config
            .as_ref()
            .map_or(0, |config| config.recent_calls as usize),
        &batch_writes,
        setup
            .state
            .get::<crate::auto::WritesSeenThrough>()
            .map_or(0, |seen| seen.through(session.messages.len())),
    );
    for (id, name, input) in tool_uses {
        // Tool arguments must be a JSON object. A non-object input
        // means the arguments could not be parsed — almost always
        // because the model's response was cut off at the output
        // token limit mid-call (the ToolUseStop handler falls back
        // to a string marker). Turn it into a recoverable tool error
        // rather than running a malformed call; the paired
        // tool_result also keeps the transcript valid.
        if !input.is_object() {
            outcomes.push(Some(PermissionOutcome::Error {
                id,
                name,
                input,
                reason: TRUNCATED_TOOL_ARGS_MESSAGE.to_string(),
            }));
            continue;
        }
        let tool = match tools.get(&name) {
            Some(t) => t,
            None => {
                outcomes.push(Some(PermissionOutcome::Error {
                    id,
                    name: name.clone(),
                    input,
                    reason: format!("unknown tool: {name}"),
                }));
                continue;
            }
        };

        if let Some(allowed) = options.visible_tools.as_deref()
            && !allowed.iter().any(|a| a == &name)
        {
            outcomes.push(Some(PermissionOutcome::Error {
                id,
                name: name.clone(),
                input,
                reason: format!("tool {name} is not exposed to this agent"),
            }));
            continue;
        }

        // The input is checked before anyone is asked about it: a call the
        // tool cannot take never reaches the user or the policy.
        if let Some(reason) = invalid_input(tool.as_ref(), &name, &input) {
            outcomes.push(Some(PermissionOutcome::Error {
                id,
                name,
                input,
                reason,
            }));
            continue;
        }
        let descriptor = match call_descriptor(tool.as_ref(), &id, &input).await {
            Ok(descriptor) => descriptor,
            Err(reason) => {
                outcomes.push(Some(PermissionOutcome::Error {
                    id,
                    name,
                    input,
                    reason,
                }));
                continue;
            }
        };
        let call = GateCall {
            name: &name,
            descriptor: &descriptor,
            input: &input,
        };
        let ctx = GateContext {
            session_id: &session.id,
            mode: permission_mode,
            cwd,
            scope: &runner.scope,
        };
        let judged = match setup.gate.check(&call, &ctx).await {
            Ok(decision) => Ok(runner
                .check_hooks(tool, &name, &id, &input, &session.id, decision)
                .await),
            Err(e) => Err(e),
        };
        // What the provider circuit lets an eligible call do, asked once per
        // call and only when nothing else keeps it from review: a probe is
        // handed out once, and the review below settles it.
        let steer_pending = options
            .inject
            .steer
            .as_ref()
            .is_some_and(|steer| steer.has_pending());
        let mut admission = match (&judged, review_config.as_ref()) {
            (Ok(GateDecision::Ask(ask)), Some(config))
                if ask.eligible_for_auto_review() && !steer_pending =>
            {
                Some(circuit.admit(config.max_provider_failures, tokio::time::Instant::now()))
            }
            _ => None,
        };
        let gate = admission.as_ref().map(|admission| admission.gate);
        let judged = match judged {
            // A call the reviewer will settle, collected here and reviewed
            // with its siblings after the loop: the whole batch classifies
            // before any review starts, and every eligible call of the
            // batch is reviewed at once.
            Ok(GateDecision::Ask(ask))
                if matches!(
                    gate,
                    Some(crate::auto::CircuitGate::Closed | crate::auto::CircuitGate::Probe)
                ) =>
            {
                let authority = setup
                    .state
                    .get::<crate::auto::AutoAuthority>()
                    .cloned()
                    .unwrap_or_default();
                let intent = authority.snapshot();
                pending.push((
                    outcomes.len(),
                    PendingReview {
                        host: review_host.unwrap().clone(),
                        config: review_config.as_ref().unwrap().clone(),
                        intent,
                        authority,
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        ask,
                        admission: admission.take().expect("an admitted call"),
                    },
                ));
                outcomes.push(None);
                continue;
            }
            Ok(GateDecision::Ask(ask))
                if review_config.is_some()
                    && ask.eligible_for_auto_review()
                    && options
                        .inject
                        .steer
                        .as_ref()
                        .is_some_and(|s| s.has_pending()) =>
            {
                guidance_changed = true;
                Ok(GateDecision::Deny {
                    reason: crate::auto::CHANGED_GUIDANCE.into(),
                })
            }
            Ok(GateDecision::Ask(ask))
                if ask.eligible_for_auto_review()
                    && review_config.as_ref().is_some_and(|config| {
                        options.auto_budget.lock().unwrap().exhausted(config)
                    }) =>
            {
                let host = review_host.unwrap();
                let config = review_config.as_ref().unwrap();
                host.0
                    .audit(&crate::auto::AutoAuditRecord::skipped(
                        &id,
                        &session.id,
                        &options.turn.turn_id,
                        crate::auto::AuditScope::Turn,
                        &name,
                        config,
                        crate::auto::ReviewReason::DenialLimit,
                    ))
                    .await?;
                store.save_durable(session).await?;
                Ok(GateDecision::Deny {
                    reason: crate::auto::ReviewReason::DenialLimit.message().into(),
                })
            }
            Ok(GateDecision::Ask(mut ask))
                if matches!(gate, Some(crate::auto::CircuitGate::Open { .. })) =>
            {
                let host = review_host.unwrap();
                let config = review_config.as_ref().unwrap();
                let detail = circuit.skip_detail(gate.unwrap());
                // A run may start with the circuit already open: the status
                // line hears of it with the first call the run keeps back.
                let untold = !std::mem::replace(
                    &mut options.auto_budget.lock().unwrap().circuit_told_open,
                    true,
                );
                if untold {
                    sink.send(TurnEvent::AutoReviewCircuit { open: true });
                }
                let audit = crate::auto::AutoAuditRecord::skipped(
                    &id,
                    &session.id,
                    &options.turn.turn_id,
                    crate::auto::AuditScope::Turn,
                    &name,
                    config,
                    crate::auto::ReviewReason::ProviderUnavailable,
                )
                .with_detail(detail);
                host.0.audit(&audit).await?;
                store.save_durable(session).await?;
                audit.annotate(&mut ask);
                Ok(GateDecision::Ask(ask))
            }
            Ok(GateDecision::Ask(mut ask)) if review_config.is_some() => {
                let reason = if ask.eligible_for_auto_review() {
                    crate::auto::ReviewReason::CheckpointChanged
                } else {
                    crate::auto::ReviewReason::ExplicitCheckpoint
                };
                let audit = crate::auto::AutoAuditRecord::skipped(
                    &id,
                    &session.id,
                    &options.turn.turn_id,
                    crate::auto::AuditScope::Turn,
                    &name,
                    review_config.as_ref().unwrap(),
                    reason,
                );
                review_host.unwrap().0.audit(&audit).await?;
                store.save_durable(session).await?;
                audit.annotate(&mut ask);
                Ok(GateDecision::Ask(ask))
            }
            other => other,
        };
        outcomes.push(Some(settle(
            judged,
            None,
            id,
            name,
            input,
            &setup.ask,
            review_config.is_some(),
        )));
    }

    // ── Phase 1b: review every eligible call of the batch at once ──
    //
    // The batch stays atomic: it settles only once every reviewed call has
    // a verdict, and the verdicts are applied in the order the model made
    // the calls.
    if !pending.is_empty() {
        // The row of each reviewed call says it is under review until the
        // batch settles it with a result, a card or a denial.
        for (_, call) in &pending {
            sink.send(TurnEvent::ToolReviewStarted {
                tool_use_id: call.id.clone(),
            });
        }
        let reports = futures_util::future::join_all(pending.iter().map(|(_, call)| {
            crate::auto::review_configured(
                &call.host,
                &call.config,
                &call.intent,
                &review_context,
                &call.name,
                &call.input,
                &setup.cancel,
            )
        }))
        .await;
        // Provider health settles for every review at once, before anything
        // below can return early, whatever becomes of the calls: a probe
        // always ends here.
        let mut pending = pending;
        for ((_, call), report) in pending.iter_mut().zip(&reports) {
            let admission =
                std::mem::replace(&mut call.admission, crate::auto::Admission::settled());
            let change = circuit.settle(
                admission,
                report,
                call.config.max_provider_failures,
                tokio::time::Instant::now(),
            );
            for notice in circuit.notices(report, &call.config, change) {
                sink.send(TurnEvent::AutoReviewNotice { notice });
            }
            match change {
                crate::auto::CircuitChange::Opened => {
                    options.auto_budget.lock().unwrap().circuit_told_open = true;
                    sink.send(TurnEvent::AutoReviewCircuit { open: true });
                }
                crate::auto::CircuitChange::Closed => {
                    options.auto_budget.lock().unwrap().circuit_told_open = false;
                    sink.send(TurnEvent::AutoReviewCircuit { open: false });
                }
                crate::auto::CircuitChange::Unchanged => {}
            }
        }
        for ((index, call), report) in pending.iter().zip(reports) {
            let proof = crate::auto::ReviewedCall {
                host: call.host.clone(),
                authority: call.authority.clone(),
                intent: call.intent.clone(),
                mode: permission_mode.into(),
                revision: setup.auth_revision(),
                config: call.config.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
                reviewer: report
                    .provider
                    .as_ref()
                    .zip(report.model.as_ref())
                    .map(|(provider, model)| format!("{provider}/{model}")),
            };
            // Review is advisory only: live gate, hooks and intent must still
            // describe the identical call after the provider yielded.
            let fresh = runner
                .judge(&session.id, &call.id, &call.name, &call.input)
                .await;
            let current = proof.current(
                &setup.current_mode(),
                setup.auth_revision(),
                &call.name,
                &call.input,
            ) && setup.policy_key() == policy_key
                && !setup.cancel.is_cancelled()
                && !options
                    .inject
                    .steer
                    .as_ref()
                    .is_some_and(|steer| steer.has_pending());
            let checkpoint = if matches!(
                &fresh,
                crate::executor::Judgement::Ask(fresh) if current && *fresh == call.ask
            ) {
                crate::auto::AuditCheckpoint::Applied
            } else {
                crate::auto::AuditCheckpoint::Changed
            };
            let audit = crate::auto::AutoAuditRecord::reviewed(
                &call.id,
                &session.id,
                &options.turn.turn_id,
                crate::auto::AuditScope::Turn,
                &call.name,
                &call.config,
                &report,
                checkpoint,
            );
            call.host.0.audit(&audit).await?;
            report.book_usage(session);
            store.save_durable(session).await?;
            if proof.authority.snapshot() != proof.intent
                || options
                    .inject
                    .steer
                    .as_ref()
                    .is_some_and(|s| s.has_pending())
            {
                guidance_changed = true;
            }
            let mut reviewed = None;
            let judged = match fresh {
                crate::executor::Judgement::Refuse { reason } => Ok(GateDecision::Deny { reason }),
                crate::executor::Judgement::Run {
                    settled,
                    repo_programs_off,
                } => Ok(GateDecision::Allow {
                    settled,
                    repo_programs_off,
                }),
                crate::executor::Judgement::Ask(fresh)
                    if current && fresh == call.ask && !guidance_changed =>
                {
                    match report.verdict {
                        crate::auto::Review::Allow => {
                            options.auto_budget.lock().unwrap().consecutive = 0;
                            reviewed = Some(Box::new(proof));
                            Ok(GateDecision::Allow {
                                settled: fresh.settled,
                                // The reviewer allowed what the gate asked
                                // about: the mode's repo-program setting
                                // stands for the run.
                                repo_programs_off: false,
                            })
                        }
                        crate::auto::Review::Deny => {
                            let mut budget = options.auto_budget.lock().unwrap();
                            budget.consecutive += 1;
                            budget.total += 1;
                            // The reviewer's own sentence travels with the
                            // denial: the model and the transcript both see
                            // why, not just that, the call was refused.
                            Ok(GateDecision::Deny {
                                reason: report.denial_reason(),
                            })
                        }
                        // One failed review is this call's card. The
                        // circuit settled above opens only after
                        // `max_provider_failures` failures in a row.
                        crate::auto::Review::Unavailable | crate::auto::Review::Defer => {
                            let mut fresh = fresh;
                            audit.annotate(&mut fresh);
                            Ok(GateDecision::Ask(fresh))
                        }
                    }
                }
                crate::executor::Judgement::Ask(mut fresh) => {
                    audit.annotate(&mut fresh);
                    Ok(GateDecision::Ask(fresh))
                }
            };
            outcomes[*index] = Some(settle(
                judged,
                reviewed,
                call.id.clone(),
                call.name.clone(),
                call.input.clone(),
                &setup.ask,
                review_config.is_some(),
            ));
        }
    }
    let outcomes: Vec<PermissionOutcome> = outcomes.into_iter().flatten().collect();

    guidance_changed |= outcomes.iter().any(|outcome| match outcome {
        PermissionOutcome::Allow {
            reviewed: Some(proof),
            ..
        } => {
            proof.authority.snapshot() != proof.intent
                || options
                    .inject
                    .steer
                    .as_ref()
                    .is_some_and(|s| s.has_pending())
        }
        _ => false,
    });
    // Classification has no effects. Abandon the whole batch, including held
    // allows, so the normal request boundary can deliver owner input first.
    if guidance_changed {
        for outcome in outcomes {
            let (id, name, input) = outcome.call();
            record_tool_error(
                session,
                store,
                sink,
                &id,
                &name,
                &input,
                crate::auto::CHANGED_GUIDANCE.into(),
            )
            .await?;
        }
        return Ok(None);
    }

    // A mode switch during asynchronous descriptors or gate hooks invalidates
    // the entire classification, before any call of the batch has run.
    if setup.policy_key() != policy_key {
        return Box::pin(run_batch(
            session,
            runner,
            setup,
            options,
            outcomes.into_iter().map(PermissionOutcome::call).collect(),
            ids_with_preview,
        ))
        .await;
    }

    // ── Phase 2: apply batch semantics ──────────────────────────

    let has_deny = outcomes
        .iter()
        .any(|o| matches!(o, PermissionOutcome::Deny { .. }));
    let has_ask = !has_deny
        && outcomes
            .iter()
            .any(|o| matches!(o, PermissionOutcome::Ask { .. }));

    if has_deny {
        // Any Deny in the batch → reject everything. Error outcomes
        // get their own specific messages; Allow/Ask tools get a
        // batch-cancelled message.
        for outcome in outcomes {
            match outcome {
                PermissionOutcome::Deny {
                    id,
                    name,
                    input,
                    reason,
                } => {
                    sink.send(TurnEvent::ToolDenied {
                        tool: name.clone(),
                        args: input.clone(),
                        reason: reason.clone(),
                    });
                    record_tool_error(session, store, sink, &id, &name, &input, reason).await?;
                }
                PermissionOutcome::Error {
                    id,
                    name,
                    input,
                    reason,
                } => {
                    record_tool_error(session, store, sink, &id, &name, &input, reason).await?;
                }
                PermissionOutcome::Allow {
                    id, name, input, ..
                } => {
                    record_tool_error(
                        session,
                        store,
                        sink,
                        &id,
                        &name,
                        &input,
                        BATCH_DENIED_TOOL_RESULT.to_string(),
                    )
                    .await?;
                }
                PermissionOutcome::Ask {
                    id, name, input, ..
                } => {
                    record_tool_error(
                        session,
                        store,
                        sink,
                        &id,
                        &name,
                        &input,
                        BATCH_DENIED_TOOL_RESULT.to_string(),
                    )
                    .await?;
                }
            }
        }
    } else if has_ask {
        // Any Ask in the batch → one approval request with all Ask items +
        // held Allow tools. Error outcomes are recorded below: they have no
        // side effects, and a hook that refuses the request needs them in
        // the order the model made the calls.
        let mut asks: Vec<AskCall> = Vec::new();
        let mut held: Vec<HeldCall> = Vec::new();
        for outcome in &outcomes {
            match outcome {
                PermissionOutcome::Error { .. } => {}
                PermissionOutcome::Allow {
                    id,
                    name,
                    input,
                    settled,
                    repo_programs_off,
                    reviewed,
                    ..
                } => {
                    held.push(HeldCall {
                        policy_key: policy_key.clone(),
                        repo_programs_off: *repo_programs_off,
                        reviewed: reviewed.as_deref().cloned(),
                        info: HeldToolInfo {
                            tool_use_id: id.to_string(),
                            tool_name: name.to_string(),
                            args: input.clone(),
                        },
                        settled: settled.clone(),
                    });
                }
                PermissionOutcome::Deny { .. } => {
                    // Already handled above (has_deny branch).
                }
                PermissionOutcome::Ask {
                    id,
                    name,
                    input,
                    ask,
                } => {
                    let approval_id = Uuid::new_v4().to_string();
                    let reason = ask
                        .reason
                        .clone()
                        .unwrap_or_else(|| "approval required".to_string());
                    asks.push(AskCall {
                        item: BatchApprovalItem {
                            tool_use_id: Some(id.clone()),
                            grants: rb_tools::permissions::PermissionEngine::approval_grants(
                                &rb_tools::permissions::ToolName::from_str(name),
                                input,
                                cwd,
                                ask.tool_asked,
                                &ask.scope,
                                ask.standing,
                            ),
                            cwd: None,
                            approval_id,
                            tool_name: name.clone(),
                            args: input.clone(),
                            reason,
                            mode: permission_mode.to_string(),
                            matched_rules: ask.matched_rules.clone(),
                            has_preview: ids_with_preview.contains_key(id),
                            preview: ids_with_preview
                                .get(id)
                                .filter(|p| p.args == *input)
                                .cloned(),
                            choices: tools
                                .get(name)
                                .map(|tool| tool.approval_choices())
                                .unwrap_or_default(),
                            editable: editable_input(name, input).map(str::to_string),
                            served: false,
                            auto_review: ask.auto_review.as_deref().cloned(),
                        },
                        pending: PendingApproval {
                            session_id: session.id.clone(),
                            standing: ask.standing,
                            tool_use_id: id.clone(),
                            tool_name: name.clone(),
                            args: input.clone(),
                            tool_asked: ask.tool_asked,
                            scope: ask.scope.clone(),
                            settled: ask.settled.clone(),
                            turn: Some(PausedTurn {
                                turn_id: options.turn.turn_id.clone(),
                                origin: options.turn.origin,
                            }),
                        },
                    });
                }
            }
        }
        tracing::info!(
            ask_count = asks.len(),
            held_count = held.len(),
            "batch approval: {} tool(s) require approval, {} held",
            asks.len(),
            held.len(),
        );
        let verdict = if runner.hooks.wants(HookEvent::ApprovalRequested) {
            let ctx = ApprovalRequestCtx {
                session_id: session.id.clone(),
                items: asks
                    .iter()
                    .map(|ask| ApprovalItemCtx {
                        tool_use_id: ask.pending.tool_use_id.clone(),
                        tool: ask.item.tool_name.clone(),
                        input: ask.item.args.clone(),
                        reason: ask.item.reason.clone(),
                        category: tools
                            .get(&ask.item.tool_name)
                            .map_or("other", |tool| category_label(tool.descriptor().category))
                            .to_string(),
                    })
                    .collect(),
            };
            runner.hooks.approval_requested(&ctx).await
        } else {
            ApprovalVerdict::Pass
        };
        if let ApprovalVerdict::Deny { reason } = verdict {
            // A hook may refuse the request and cannot grant it. The batch
            // is atomic, so nothing in it runs and no one is asked. The
            // results go in the order the model made the calls.
            for outcome in outcomes {
                match outcome {
                    PermissionOutcome::Ask {
                        id, name, input, ..
                    } => {
                        sink.send(TurnEvent::ToolDenied {
                            tool: name.clone(),
                            args: input.clone(),
                            reason: reason.clone(),
                        });
                        record_tool_error(session, store, sink, &id, &name, &input, reason.clone())
                            .await?;
                    }
                    PermissionOutcome::Allow {
                        id, name, input, ..
                    } => {
                        record_tool_error(
                            session,
                            store,
                            sink,
                            &id,
                            &name,
                            &input,
                            BATCH_DENIED_TOOL_RESULT.to_string(),
                        )
                        .await?;
                    }
                    PermissionOutcome::Error {
                        id,
                        name,
                        input,
                        reason,
                    } => {
                        record_tool_error(session, store, sink, &id, &name, &input, reason).await?;
                    }
                    PermissionOutcome::Deny { .. } => {
                        // Unreachable: has_ask excludes a deny.
                    }
                }
            }
        } else {
            if setup.policy_key() != policy_key {
                return Box::pin(run_batch(
                    session,
                    runner,
                    setup,
                    options,
                    outcomes.into_iter().map(PermissionOutcome::call).collect(),
                    ids_with_preview,
                ))
                .await;
            }
            for outcome in &outcomes {
                if let PermissionOutcome::Error {
                    id,
                    name,
                    input,
                    reason,
                } = outcome
                {
                    record_tool_error(session, store, sink, id, name, input, reason.clone())
                        .await?;
                }
            }
            approval_request = Some(ApprovalRequest { asks, held });
        }
    } else {
        // All Allow (or Error) → execute allowed tools, record
        // errors, in the order the model made the calls. Each stretch of
        // allowed calls runs through the executor, which runs consecutive
        // shared calls at once. A cancel that landed during an earlier tool
        // of this batch stops the rest from starting. They are answered as
        // cancelled once the batch winds down.
        let mut remaining = outcomes.into_iter().peekable();
        while let Some(outcome) = remaining.next() {
            if setup.policy_key() != policy_key {
                let rest = std::iter::once(outcome)
                    .chain(remaining)
                    .map(PermissionOutcome::call)
                    .collect();
                return Box::pin(run_batch(
                    session,
                    runner,
                    setup,
                    options,
                    rest,
                    ids_with_preview,
                ))
                .await;
            }
            match outcome {
                PermissionOutcome::Allow { .. } => {
                    // Shared calls start together at this boundary; a mode
                    // switch while they are running cannot revoke one already
                    // in flight. The next group is checked again above.
                    let mut group = vec![outcome];
                    if matches!(&group[0], PermissionOutcome::Allow { name, .. } if runner.is_shared(name))
                    {
                        while matches!(remaining.peek(), Some(PermissionOutcome::Allow { name, .. }) if runner.is_shared(name))
                        {
                            group.push(remaining.next().expect("peeked call"));
                        }
                    }
                    let calls: Vec<_> = group
                        .iter()
                        .map(|outcome| match outcome {
                            PermissionOutcome::Allow {
                                id,
                                name,
                                input,
                                settled,
                                repo_programs_off,
                                reviewed,
                            } => Call {
                                id,
                                name,
                                input,
                                settled,
                                repo_programs_off: *repo_programs_off,
                                approved: false,
                                reviewed: reviewed.as_deref(),
                                judged_mode: Some(&policy_key),
                                edited: None,
                            },
                            _ => unreachable!(),
                        })
                        .collect();
                    runner.run_in_order(session, &calls).await?;
                }
                PermissionOutcome::Error {
                    id,
                    name,
                    input,
                    reason,
                } => {
                    record_tool_error(session, store, sink, &id, &name, &input, reason).await?;
                }
                PermissionOutcome::Deny { .. } | PermissionOutcome::Ask { .. } => unreachable!(),
            }
        }
    }

    Ok(approval_request)
}
