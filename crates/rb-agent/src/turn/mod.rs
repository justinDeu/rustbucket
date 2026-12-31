//! One turn of the agent loop: the model answers, its tool calls run or wait
//! for approval, and the loop goes on until the model stops calling tools.

mod batch;
mod edit;
#[cfg(test)]
mod failure_tests;
#[cfg(test)]
mod invariant_tests;
#[cfg(test)]
mod live_mode_tests;
mod malformed;
mod notes;
#[cfg(test)]
mod notes_tests;
mod options;
mod record;
mod request;
mod stream;
#[cfg(test)]
mod stream_tests;

pub(crate) use edit::edited_note;
pub use edit::{EditedInput, check_edit, editable_input};
pub use options::{
    AskCall, AskPolicy, DEFAULT_MAX_CONTINUATIONS, EventSink, HANDOFF_STOP, HeldCall,
    InjectOptions, ModelParams, PARK_STOP, RequestGuard, RunTurnOptions, TOOL_STOP, TurnInput,
    TurnLimits, TurnMeta, TurnOutcome, TurnSetup,
};

use crate::agents::AgentDefinition;
use crate::context::ContextPolicy;
use crate::context::compact::{CompactionContext, CompactionOutcome};
use crate::executor::{Call, ToolExecutor};
use crate::hooks::RequestDraft;
use crate::images::ImageIngest;
use crate::session::SessionLog;
use crate::session::SessionRecord;
use crate::session::blobs::BlobStore;
use crate::session::transcript::{INTERRUPTED_TOOL_RESULT, open_tool_calls};
use anyhow::Result;
use rb_providers::{ReasoningEffort, StopReason};
use rb_schema::event::{FailureKind, TurnEvent};
use rb_schema::hook::{
    HookError, InjectReason, Note, NoteSpec, ToolCallRef, TurnEndCtx, TurnEndDirective,
    TurnErrorCtx, TurnStartCtx, TurnStepCtx,
};
use rb_schema::transcript::CompactionTrigger;
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use rb_tools::scope::ScopeRoots;
use record::{
    answer_open_calls, finish_cancelled_turn, interrupted_reply_error, save_interrupted_reply,
};
use request::{build_request, prepare_images};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

/// How many replies in a row may say they are not over before the turn ends
/// anyway. The codex CLI has no limit; this keeps a model that only ever
/// pauses from spinning.
const MAX_PAUSES_IN_A_ROW: u32 = 8;

/// Run one full turn for a session. The caller holds the session's lock
/// for the entire turn — that is the right granularity, because turns
/// within a single session must serialize while turns across different
/// sessions run independently.
///
/// The turn's hooks fire here: `turn.start` first, then `turn.complete`
/// whichever way the loop ends, errors included. A `turn.complete` hook that
/// asks to go on (and only on a turn that finished by itself) has its text
/// reach the model as a note of kind `continue`, and the loop runs again, up
/// to the turn's `max_continuations`.
pub async fn run_turn_with_options(
    setup: &TurnSetup,
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: EventSink,
    input: TurnInput,
    options: RunTurnOptions,
) -> Result<TurnOutcome> {
    if let Some(queue) = &options.inject.queue {
        queue.begin_turn(&options.turn.turn_id);
        // Live records can include changes from a failed save. Establish
        // durability before treating them as recovery evidence for an ack.
        if session
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|block| matches!(block, ContentBlock::Reminder { .. }))
        {
            store.save_durable(session).await?;
        }
        // A crash after saving a reminder but before saving its mailbox ack
        // must not send the same delegation a second time.
        for block in session.messages.iter().flat_map(|message| &message.content) {
            if let ContentBlock::Reminder { key, .. } = block {
                queue.message_delivered(key);
            }
        }
    }
    if let Some(authority) = setup.state.get::<crate::auto::AutoAuthority>() {
        authority.publish(session);
    }
    let provider = &setup.provider;
    // Best-effort, non-blocking refresh of account-level subscription usage
    // (the ChatGPT/Codex 5-hour window + weekly cap). Runs once per turn; only
    // providers with a subscription surface actually hit the network, and the
    // detached task never delays or fails the turn — it just updates the
    // snapshot whenever it resolves.
    let sub_provider = provider.clone();
    let sub_sink = sink.clone();
    let sub_provider_name = setup.model.provider.clone();
    tokio::spawn(async move {
        match sub_provider.subscription_usage().await {
            Ok(Some(usage)) => {
                sub_sink.send(TurnEvent::SubscriptionUsageUpdated {
                    usage,
                    provider: Some(sub_provider_name),
                });
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "subscription usage fetch failed"),
        }
    });

    let hooks = setup.hooks.as_ref();
    let sink = sink.with_hooks(setup.hooks.clone());
    let session_id = session.id.clone();
    let meta = &options.turn;
    // The turn's hooks live in the turn, continuations included, and its
    // cancel token reaches the ones in flight.
    let _scope = crate::hooks::TurnScope::open(setup.hooks.clone(), &session_id, &setup.cancel);
    hooks
        .turn_start(&TurnStartCtx {
            session_id: session_id.clone(),
            turn_id: meta.turn_id.clone(),
            origin: meta.origin,
        })
        .await;

    // `context.inject` hooks are told the local date. Read once per turn.
    let date = match &options.inject.date {
        Some(date) => date.clone(),
        None => crate::prompt::local_date().await,
    };
    let mut input = input;
    let mut opening = match &mut input {
        TurnInput::Wake(notes) => std::mem::take(notes),
        _ => Vec::new(),
    };
    let mut continuations = 0u32;
    let outcome = loop {
        let result = run_loop(
            setup,
            session,
            store,
            &sink,
            input,
            std::mem::take(&mut opening),
            &options,
            &date,
        )
        .await;
        let error = result.as_ref().err().map(|err| HookError {
            code: error_code(err).to_string(),
            message: format!("{err:#}"),
        });
        if let Some(error) = &error {
            hooks
                .turn_error(&TurnErrorCtx {
                    session_id: session_id.clone(),
                    turn_id: meta.turn_id.clone(),
                    code: error.code.clone(),
                    message: error.message.clone(),
                    retryable: false,
                    attempt: 0,
                })
                .await;
        }
        let directive = hooks
            .turn_complete(&TurnEndCtx {
                session_id: session_id.clone(),
                turn_id: meta.turn_id.clone(),
                stop_reason: outcome_label(&result),
                origin: meta.origin,
                continuations,
                error,
                cwd: setup.cwd.to_string_lossy().into_owned(),
            })
            .await;
        let text = match directive {
            TurnEndDirective::None => break result,
            TurnEndDirective::Continue { text } => text,
            TurnEndDirective::ContinueIfIdle { text } => {
                if setup.cancel.is_cancelled()
                    || options
                        .inject
                        .steer
                        .as_ref()
                        .is_some_and(|s| s.has_waiting_input())
                {
                    break result;
                }
                text
            }
        };
        // Only a turn the model ended by itself goes on. A cancel, a pause for
        // approval, the turn cap, an error and a tool that stopped the turn
        // all stand.
        let finished = matches!(
            &result,
            Ok(TurnOutcome::Completed { stop_reason })
                if !matches!(stop_reason, StopReason::Other(label)
                    if label == FailureKind::MaxTurns.as_str() || label == HANDOFF_STOP || label == TOOL_STOP || label == PARK_STOP || label == "auto_denial_limit")
        );
        if !finished || continuations >= meta.max_continuations || text.trim().is_empty() {
            break result;
        }
        continuations += 1;
        // The note opens the next step, so the step always has something
        // new for the model.
        opening = vec![Note::core(NoteSpec::new("continue", text).kind("continue"))];
        input = TurnInput::Continue;
    };
    if matches!(
        &outcome,
        Ok(TurnOutcome::Completed {
            stop_reason: StopReason::EndTurn
        })
    ) {
        let _ = meta.normal_end.set(meta.origin);
    }
    outcome
}

/// The executor for the tool calls made under `setup`: the directories the
/// file tools may use (the working directory, `roots` and the session's
/// spill directory), and the state every call gets. A turn builds one, and
/// so does a host that runs a call from outside a turn, an MCP client's.
pub fn tool_executor<'a>(
    setup: &'a TurnSetup,
    store: &'a dyn SessionLog,
    sink: &'a EventSink,
    options: &'a RunTurnOptions,
    roots: &[rb_schema::session::WorkspaceRoot],
) -> ToolExecutor<'a> {
    let cwd = setup.cwd.as_path();
    let spill_dir = options.tool_output_dir.clone();
    let mut scope = ScopeRoots::new(cwd, roots, Some(&spill_dir));
    if let Some(plan) = setup.state.get::<rb_tools::plan::PlanFile>() {
        scope = scope.with_plan_file(plan);
    }
    // An isolated child works in its own copy: its parent's real workspace
    // stays readable and every write into it is refused, whatever the
    // policy would allow. A child of an isolated child inherits the zones
    // and adds its own.
    if let Some(zones) = setup.state.get::<rb_tools::scope::WriteRefusals>() {
        scope = scope.with_write_refusals(zones.clone());
    }

    let state = setup.state.clone();

    // Where a tool's pictures are kept, and what they are shrunk to.
    let images = options.blob_dir.as_ref().map(|dir| ImageIngest {
        store: BlobStore::new(dir),
        limits: setup.model.images.limits,
        converter: options.image_converter.clone(),
        cwd: setup.cwd.clone(),
    });

    ToolExecutor {
        tools: &setup.tools,
        hooks: setup.hooks.as_ref(),
        gate: setup.gate.as_ref(),
        mode: setup.mode.as_str(),
        live_mode: setup.live_mode.as_deref(),
        live_policy_key: setup.live_policy_key.as_deref(),
        live_auth_revision: setup.live_auth_revision.as_deref(),
        turn_id: options.turn.turn_id.as_str(),
        store,
        sink,
        cwd,
        cancel: Some(&setup.cancel),
        max_tool_result_chars: options.max_tool_result_chars,
        spill_dir,
        scope,
        state,
        agent: setup.active_agent.as_ref().map(|agent| agent.name.clone()),
        images,
        host_marks: Default::default(),
        stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        parked: Default::default(),
    }
    .with_lifecycle_stop(options.boundary_stop.clone())
}

/// The loop of a turn, until the model stops calling tools, the turn is
/// cancelled or pauses for approval, or a request fails. `opening` holds the
/// notes from a wake or continuation for the loop's first request.
#[allow(clippy::too_many_arguments)]
async fn run_loop(
    setup: &TurnSetup,
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: &EventSink,
    input: TurnInput,
    opening: Vec<Note>,
    options: &RunTurnOptions,
    date: &str,
) -> Result<TurnOutcome> {
    let provider = &setup.provider;
    let tools = &setup.tools;
    let hooks = setup.hooks.as_ref();
    let cwd = setup.cwd.as_path();
    let model = setup.model.model.as_str();
    let context = setup.context.as_ref();
    let cancel_token = Some(setup.cancel.clone());

    // Every tool call of this turn runs through this one runner, whether
    // the permission engine allowed it or the user approved it.
    let runner = tool_executor(setup, store, sink, options, &session.workspace_roots);

    // Approval continuation: the turn paused on these calls and they may
    // now run. A call that is no longer open (the session moved on and it
    // was answered as interrupted) is skipped, so no call gets two results.
    if let TurnInput::Approved {
        tool_use_ids,
        held,
        held_policy_key,
        settled,
        edited,
        end_turn,
    } = &input
        && !tool_use_ids.is_empty()
    {
        let approved: Vec<_> = open_tool_calls(&session.messages)
            .into_iter()
            .filter(|call| tool_use_ids.contains(&call.id))
            .collect();
        let held_key = held_policy_key.as_deref();
        let calls: Vec<Call<'_>> = approved
            .iter()
            .map(|call| Call {
                id: &call.id,
                name: &call.name,
                input: edited.get(&call.id).map_or(&call.input, |edit| &edit.input),
                settled: settled.get(&call.id).map_or(&[][..], Vec::as_slice),
                repo_programs_off: held
                    .iter()
                    .find(|held| held.info.tool_use_id == call.id)
                    .is_some_and(|held| held.repo_programs_off),
                approved: true,
                reviewed: held
                    .iter()
                    .find(|held| held.info.tool_use_id == call.id)
                    .and_then(|held| held.reviewed.as_ref()),
                judged_mode: held_key
                    .filter(|_| held.iter().any(|held| held.info.tool_use_id == call.id)),
                edited: edited.get(&call.id),
            })
            .collect();
        for call in &calls {
            if held.iter().any(|held| held.info.tool_use_id == call.id)
                && held_policy_key.as_deref() != Some(setup.policy_key().as_str())
            {
                record::record_tool_error(
                    session, store, sink, call.id, call.name, call.input,
                    "Tool call not run: the permission mode changed while this auto-allowed call was held. Ask the model to retry it under the current mode.".into(),
                ).await?;
            } else {
                runner.run_in_order(session, &[*call]).await?;
            }
        }
        if is_cancelled(&cancel_token) {
            finish_cancelled_turn(session, store, sink).await?;
            return Ok(TurnOutcome::Cancelled);
        }
        park(session, store, &runner).await?;
        if *end_turn {
            return Ok(TurnOutcome::Completed {
                stop_reason: StopReason::Other(HANDOFF_STOP.to_string()),
            });
        }
        // A call the approval opened asked the turn to stop: its result is
        // recorded, and the loop's first request would only ask the model to
        // say goodbye.
        if runner.asked_to_stop() {
            return Ok(TurnOutcome::Completed {
                stop_reason: StopReason::Other(TOOL_STOP.to_string()),
            });
        }
    }

    // Output reserved for the reply in every request of this turn, which the
    // compaction threshold leaves out of the usable window.
    let output_reserve = setup.model.output_limit.resolve(
        setup
            .active_agent
            .as_ref()
            .and_then(|agent| agent.model.max_tokens),
    );
    // What a compaction this turn runs against. The policy decides whether
    // one runs.
    let compaction = CompactionContext {
        provider: provider.as_ref(),
        store,
        sink,
        cancel: cancel_token.as_ref(),
        session_provider: &setup.model.provider,
        session_model: model,
        config_dir: setup.prompt.config_dir(),
        project_files: setup.prompt.reads_project_files(),
        cwd,
        reserve: output_reserve,
        prompt: Some(&setup.prompt),
        pricing: &setup.model.pricing,
    };
    // Set once a compaction ran (or failed) for the request about to go out,
    // so a request the provider still refuses is not compacted again: one
    // retry, then the error stands.
    let mut compacted_for_request = false;
    // Set when an automatic compaction failed. The same summary request
    // would most likely fail again, so the rest of the turn goes without one
    // rather than paying for a failed attempt in front of every request.
    // Recovery from an overflow stays separate and still gets its one try.
    let mut auto_compaction_failed = false;
    // The notes of the first request, and why they are collected. Every
    // later request follows a tool batch.
    let delivery = notes::DeliveryPoint {
        setup,
        options,
        store,
        sink,
        spill_dir: &runner.spill_dir,
        date,
    };
    let mut wake = matches!(input, TurnInput::Wake(_));
    let mut reason = match &input {
        TurnInput::Wake(_) if options.turn.origin == rb_schema::hook::TurnOrigin::Goal => {
            InjectReason::Goal
        }
        TurnInput::Wake(_) => InjectReason::Wake,
        TurnInput::Approved { .. } => InjectReason::AfterTools,
        TurnInput::Continue if !opening.is_empty() => InjectReason::Continue,
        TurnInput::Continue if options.inject.resumed => InjectReason::Resume,
        TurnInput::Continue => InjectReason::TurnStart,
    };
    let mut opening = opening;
    // Set once a model refused a system message and its notes switched to
    // text, so that request is sent again only once.
    let mut note_render_retried = false;
    // Replies since the last tool call that asked to go on.
    let mut paused_in_a_row = 0;
    // The lead presents the plan. A child can be constrained by its
    // planning parent without having to present a plan of its own.
    let interactive_plan = matches!(
        setup.state.get::<rb_schema::session::SessionOrigin>(),
        Some(rb_schema::session::SessionOrigin::Tui)
    ) && setup.active_agent.is_none()
        && tools.get("exit_plan").is_some()
        && options
            .visible_tools
            .as_ref()
            .is_none_or(|names| names.iter().any(|name| name == "exit_plan"));
    let mut reminded_to_submit_plan = false;

    loop {
        // A parked turn makes no request: the host writes the parked call's
        // result and continues it (`selfdev_reload` across a daemon swap).
        if session.parked.is_some() {
            store.save_durable(session).await?;
            return Ok(TurnOutcome::Completed {
                stop_reason: StopReason::Other(PARK_STOP.to_string()),
            });
        }
        // Unlike cancellation this never interrupts a tool. Every dispatched
        // call has returned before this boundary, and no new request starts.
        if options
            .boundary_stop
            .as_ref()
            .is_some_and(|stop| stop.load(std::sync::atomic::Ordering::Acquire))
            || options
                .pause_before_request
                .as_ref()
                .is_some_and(|pause| pause())
        {
            store.save_durable(session).await?;
            return Ok(TurnOutcome::Completed {
                stop_reason: StopReason::Other(HANDOFF_STOP.to_string()),
            });
        }
        if let Some(guard) = &options.request_guard {
            guard.before_request(session, store).await?;
        }

        // Top-of-iteration check: bail before kicking off another HTTP
        // round-trip if the user has already cancelled. Safe — every
        // previous iteration's tool_use blocks must have been answered
        // (otherwise the outer loop would have broken out below), so
        // returning here leaves the transcript in a valid shape.
        if is_cancelled(&cancel_token) {
            return Ok(TurnOutcome::Cancelled);
        }

        // Child runs retain their count even if compaction removed old
        // answers or a steer added a user message.
        // Every tool call of the last answer has its result by now, so
        // stopping here leaves the transcript valid, as a cancel does.
        if let Some(limit) = setup.limits.max_turns
            && options.run_turns.as_ref().map_or_else(
                || answers_this_turn(&session.messages),
                |turns| turns.load(Ordering::Relaxed),
            ) >= limit
        {
            sink.send(TurnEvent::TurnLimitReached {
                session_id: session.id.clone(),
                max_turns: limit,
            });
            return Ok(TurnOutcome::Completed {
                stop_reason: StopReason::Other(FailureKind::MaxTurns.as_str().to_string()),
            });
        }

        // A tool call with no result makes the provider reject the request.
        // The loop answers every call it dispatches, so this only finds
        // calls orphaned earlier: by a daemon restart, a crash mid-tool, or
        // a turn that moved on while an approval was still pending.
        answer_open_calls(session, store, sink, INTERRUPTED_TOOL_RESULT).await?;

        // Near the context window: summarize the older part of the
        // conversation before this request rather than let it fail.
        if !compacted_for_request
            && !auto_compaction_failed
            && context.should_compact(session, output_reserve)
        {
            compacted_for_request = true;
            // A failed compaction is reported and the request goes out
            // anyway: it may still fit.
            match context
                .compact(&compaction, session, CompactionTrigger::Auto, None)
                .await?
            {
                CompactionOutcome::Cancelled => {
                    return Ok(TurnOutcome::Cancelled);
                }
                CompactionOutcome::Failed(_) => auto_compaction_failed = true,
                // Clearing is a guess at what fits. A request the provider
                // still refuses gets its summary.
                CompactionOutcome::Cleared => compacted_for_request = false,
                CompactionOutcome::Compacted
                | CompactionOutcome::NothingToCompact
                | CompactionOutcome::Skipped(_) => {}
            }
        }
        // What the user typed while the turn ran joins it here, as their own
        // words after the tool results, and in front of the notes below.
        let steered = delivery.deliver_steers(session).await?;
        // Keep this harness context separate from other notes: a mixed note
        // message inherits a kept lifetime and would leak into later turns.
        let steering_context = steered.then(|| {
            let mut spec = NoteSpec::new(
                "steering_context",
                "The user sent guidance during the ongoing task. Incorporate it and continue the original task. A status question does not by itself cancel the task. If the user explicitly stops, pauses, or replaces the task, follow that instruction instead. Do not continue after the task is done.",
            )
            .kind("steering_context");
            spec.lifetime = rb_schema::hook::NoteLifetime::Cleared;
            Note::core(spec)
        });
        // Snapshot before this boundary takes the queue. A message racing with
        // delivery either joins this request or remains pending and extends an
        // EndTurn; an older budget-deferred message does neither repeatedly.
        let message_epoch = options
            .inject
            .queue
            .as_ref()
            .map(|queue| queue.message_epoch());
        // Notes go in front of the model now, after the pending tail (the
        // user's message or the batch's results), so the transcript keeps its
        // shape: hook notes, the queue (background jobs, monitors, clients)
        // and the turn's own opening. They are in the saved transcript
        // before the request leaves.
        let delivered = delivery
            .deliver(
                session,
                reason,
                std::mem::take(&mut opening),
                steering_context,
            )
            .await?;
        reason = InjectReason::AfterTools;
        // A wake with nothing left to say (the running turn took the notice
        // first) has no request to make: the model already answered.
        if wake
            && !delivered
            && session
                .messages
                .iter()
                .rev()
                .find(|m| m.role != Role::System)
                .is_none_or(|m| m.role == Role::Assistant)
        {
            return Ok(TurnOutcome::Completed {
                stop_reason: StopReason::EndTurn,
            });
        }

        let mut request = build_request(
            session,
            tools,
            cwd,
            &setup.model.provider,
            model,
            setup.active_agent.as_ref(),
            &setup.prompt,
            context,
            options.visible_tools.as_deref(),
        )
        .await;
        // A queued turn belongs to its submitting terminal. Keep this out of
        // the session prompt, the saved log and the stable cache prefix.
        if let Some(caps) = setup.state.get::<rb_schema::diagrams::Diagrams>() {
            let review = request
                .tools
                .iter()
                .any(|tool| tool.name == "preview_excalidraw");
            request.system.push(rb_providers::SystemBlock {
                text: request::diagram_instructions(*caps, review),
                cache: false,
            });
        }
        // `build_request` leaves only an agent definition's own limit in
        // place. It wins over the per-model default, never over the model's
        // documented maximum.
        request.max_tokens = setup.model.output_limit.resolve(request.max_tokens);
        request.reasoning_effort = effective_reasoning_effort(
            session,
            setup.active_agent.as_ref(),
            setup.model.reasoning_effort,
            setup.model.effort_policy.as_ref(),
        );
        prepare_images(&mut request, &setup.model.images, runner.images.as_ref()).await;
        request.note_render = notes::note_render(session, model, options.inject.caps);
        request.note_clear_at = options.inject.caps.is_some_and(|caps| caps.system_clear_at);
        let sent_note_render = request.note_render;
        hooks
            .provider_request(&mut RequestDraft::new(&mut request))
            .await;
        // What the request holds, as it goes out: the last word on where
        // the context's tokens are, reported with the response's usage.
        let breakdown = crate::context::compact::request_breakdown(&request, &session.messages);
        // A cancel stops a request that has not answered yet, not only one
        // that streams: a provider that never answers cannot hold the turn.
        let send_result = match &cancel_token {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    finish_cancelled_turn(session, store, sink).await?;
                    return Ok(TurnOutcome::Cancelled);
                }
                result = provider.send(request) => result,
            },
            None => provider.send(request).await,
        };
        let stream = match send_result {
            Ok(stream) => stream,
            Err(err) => {
                // The request never left: nothing arrived by definition, so
                // the safe fixes may send it again.
                match recover_without_content(
                    &err,
                    session,
                    store,
                    context,
                    &compaction,
                    sent_note_render,
                    &mut note_render_retried,
                    &mut compacted_for_request,
                )
                .await?
                {
                    FailureRecovery::SendAgain => continue,
                    FailureRecovery::Cancelled => return Ok(TurnOutcome::Cancelled),
                    FailureRecovery::Report => return Err(err),
                }
            }
        };

        let stream::Streamed {
            blocks,
            pending,
            text_buf,
            thinking_buf,
            stop_reason: final_stop_reason,
            usage: final_usage,
            cancelled: cancelled_during_stream,
            error: stream_error,
        } = stream::read_stream(
            stream,
            &cancel_token,
            sink,
            tools,
            cwd,
            &runner.scope,
            &runner.state,
            setup.active_agent.is_none(),
            (&session.id, &options.turn.turn_id),
        )
        .await;

        // The provider failed. Before any content arrived there is nothing
        // to keep and the error is all there is to report, so the request
        // may be fixed and sent again — a refusal of system messages
        // arrives this way too, because production's retrying provider
        // never fails `send` itself. After content arrived the reply the
        // user watched must not vanish, and a retry would replay it: keep
        // the part that is safe to keep, then report why it stops there.
        if let Some(err) = stream_error {
            let nothing_arrived = blocks.is_empty()
                && text_buf.is_empty()
                && thinking_buf.is_empty()
                && pending.is_empty();
            if nothing_arrived {
                match recover_without_content(
                    &err,
                    session,
                    store,
                    context,
                    &compaction,
                    sent_note_render,
                    &mut note_render_retried,
                    &mut compacted_for_request,
                )
                .await?
                {
                    FailureRecovery::SendAgain => continue,
                    FailureRecovery::Cancelled => return Ok(TurnOutcome::Cancelled),
                    FailureRecovery::Report => {}
                }
            }
            let kept = save_interrupted_reply(session, store, sink, blocks, text_buf, thinking_buf)
                .await?;
            return Err(if kept {
                interrupted_reply_error(err)
            } else {
                err
            });
        }

        if cancelled_during_stream {
            stream::save_cancelled_reply(session, store, sink, blocks, text_buf, thinking_buf)
                .await?;
            return Ok(TurnOutcome::Cancelled);
        }

        let step_usage = final_usage.clone().unwrap_or_default();
        let blocks = stream::record_reply(
            session,
            store,
            sink,
            blocks,
            text_buf,
            thinking_buf,
            final_usage,
            &setup.model,
            setup.context.context_window(),
            Some(breakdown),
        )
        .await?;
        if let Some(turns) = &options.run_turns {
            turns.fetch_add(1, Ordering::Relaxed);
        }
        // The provider took the request, so the next one may compact again.
        compacted_for_request = false;

        let tool_uses: Vec<(String, String, serde_json::Value)> = blocks
            .iter()
            .filter_map(|b| {
                if let ContentBlock::ToolUse {
                    id, name, input, ..
                } = b
                {
                    Some((id.clone(), name.clone(), input.clone()))
                } else {
                    None
                }
            })
            .collect();

        hooks
            .turn_step(&TurnStepCtx {
                session_id: session.id.clone(),
                turn_id: options.turn.turn_id.clone(),
                step: answers_this_turn(&session.messages),
                stop_reason: stop_reason_label(&final_stop_reason),
                usage: step_usage,
                tool_calls: tool_uses
                    .iter()
                    .map(|(id, name, _)| ToolCallRef {
                        id: id.clone(),
                        name: name.clone(),
                    })
                    .collect(),
            })
            .await;

        // Tool-use ids whose block carries a non-empty preview payload
        // (e.g. the edit_file diff the transcript renders above the
        // approval prompt). The approval card reads this to decide
        // whether it can honestly point at a rendered diff.
        let ids_with_preview: std::collections::HashMap<
            String,
            rb_schema::approval::ApprovalPreview,
        > = blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse {
                    id,
                    input,
                    preview: Some(p),
                    ..
                } if !p.is_empty() => Some((
                    id.clone(),
                    rb_schema::approval::ApprovalPreview {
                        tool_use_id: id.clone(),
                        args: input.clone(),
                        text: p.clone(),
                        revision: None,
                    },
                )),
                _ => None,
            })
            .collect();

        // The turn normally continues only when the model asked to use
        // tools (StopReason::ToolUse). But the model can also be cut off
        // mid-tool-call when it hits the output token limit
        // (StopReason::MaxTokens): the assistant message then carries
        // tool_use blocks with no matching tool_result. We must still
        // dispatch those — every tool_use needs a paired tool_result
        // (providers reject dangling tool_uses), and dispatch is how the
        // model learns its call was truncated: its arguments fail to
        // parse, so it gets a tool error telling it to retry smaller.
        // Only end the turn when there are no tools to run.
        if tool_uses.is_empty() {
            // The model said its reply is not over: send the conversation
            // back as it stands, as the codex CLI does. A model that keeps
            // pausing without doing anything is stopped after a few.
            if matches!(final_stop_reason, StopReason::PauseTurn)
                && paused_in_a_row < MAX_PAUSES_IN_A_ROW
            {
                paused_in_a_row += 1;
                // The reply is the model's own: the request after it goes
                // on with it, whether or not the turn began as a wake.
                wake = false;
                continue;
            }
            if matches!(final_stop_reason, StopReason::ToolUse) {
                tracing::warn!(
                    "stop_reason was ToolUse but no tool_use blocks were produced; ending turn"
                );
            }
            // Owner steers and actionable delegation messages that arrived
            // while this answer streamed get the same safe-boundary behavior.
            if matches!(final_stop_reason, StopReason::EndTurn)
                && (options
                    .inject
                    .steer
                    .as_ref()
                    .is_some_and(|steer| steer.has_pending())
                    || options.inject.queue.as_ref().is_some_and(|queue| {
                        queue.has_actionable_message()
                            && message_epoch.is_some_and(|epoch| queue.message_epoch() != epoch)
                    }))
            {
                continue;
            }
            // Give the model one correction if it stopped before submitting
            // the plan. Never loop on a model that ignores the requirement.
            if interactive_plan
                && matches!(final_stop_reason, StopReason::EndTurn)
                && setup.current_mode() == "plan"
            {
                anyhow::ensure!(
                    !reminded_to_submit_plan,
                    "Plan mode ended without a plan. The model did not call exit_plan."
                );
                reminded_to_submit_plan = true;
                let mut note = NoteSpec::new(
                    "plan_required",
                    "Submit the complete plan now with exit_plan. Use ask if a user decision is needed.",
                );
                note.lifetime = rb_schema::hook::NoteLifetime::Cleared;
                opening.push(Note::core(note));
                reason = InjectReason::Continue;
                continue;
            }
            return Ok(TurnOutcome::Completed {
                stop_reason: final_stop_reason,
            });
        }

        // Cooperative cancel at the batch boundary. If the user
        // cancelled after this assistant message (with its tool_use
        // blocks) was persisted but before we dispatched the batch,
        // stub every tool_use with a cancellation tool_result and
        // return. A cancel that lands later, while the batch runs, is
        // picked up between tools and once more after the batch.
        if is_cancelled(&cancel_token) {
            finish_cancelled_turn(session, store, sink).await?;
            return Ok(TurnOutcome::Cancelled);
        }

        paused_in_a_row = 0;
        let approval_request = batch::run_batch(
            session,
            &runner,
            setup,
            options,
            tool_uses,
            &ids_with_preview,
        )
        .await?;

        // A cancel that landed while the batch ran ends the turn here. It
        // also wins over an approval request not yet announced: the user
        // asked to stop, not to be asked.
        if is_cancelled(&cancel_token) {
            finish_cancelled_turn(session, store, sink).await?;
            return Ok(TurnOutcome::Cancelled);
        }
        // Durable before anything else ends the turn, an approval included:
        // the continuation that answers it then parks too.
        park(session, store, &runner).await?;

        if setup
            .state
            .get::<crate::auto::AutoReviewHandle>()
            .and_then(|host| host.0.config(&setup.current_mode()))
            .is_some_and(|config| options.auto_budget.lock().unwrap().exhausted(&config))
        {
            return Ok(TurnOutcome::Completed {
                stop_reason: StopReason::Other("auto_denial_limit".into()),
            });
        }

        // An open approval wins over a stop asked in the same batch: its
        // calls still have no results, and the turn that answers them checks
        // the stop again.
        if let Some(request) = approval_request {
            return Ok(TurnOutcome::AwaitingApproval {
                asks: request.asks,
                held: request.held,
            });
        }

        // A call of this batch asked the turn to stop (`submit_result`
        // recording its result): the batch's results are recorded, and one
        // more request would only ask the model to say goodbye.
        if runner.asked_to_stop() {
            return Ok(TurnOutcome::Completed {
                stop_reason: StopReason::Other(TOOL_STOP.to_string()),
            });
        }
    }
}

/// Record the call a tool of the batch parked the turn on, durably, so a
/// daemon that takes over finds it. The loop's next pass ends the turn.
async fn park(
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    runner: &ToolExecutor<'_>,
) -> Result<()> {
    let Some(call_id) = runner.parked_call() else {
        return Ok(());
    };
    if session.parked.is_none() {
        // The receipt names the swap the call waits for.
        let generation = session
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|block| match block {
                rb_schema::transcript::ContentBlock::ToolResult {
                    tool_use_id,
                    display: Some(display),
                    ..
                } if *tool_use_id == call_id => display["generation"].as_u64(),
                _ => None,
            });
        session.parked = Some(rb_schema::session::ParkedCall {
            call_id,
            since: rb_schema::transcript::now_unix(),
            generation,
        });
        store.save_durable(session).await?;
    }
    Ok(())
}

/// What the loop does with a provider failure it may recover from.
enum FailureRecovery {
    /// The request was fixed and goes again.
    SendAgain,
    /// Nothing can be fixed: the error stands.
    Report,
    /// A recovery compaction was cancelled.
    Cancelled,
}

/// Recover from a provider failure that arrived with no content in front of
/// it — the only shape in which sending the request again is safe, since
/// nothing was shown to the user and nothing recorded, so no reply is
/// replayed. Production wraps every provider in
/// [`rb_providers::RetryingProvider`], whose `send` never fails: its
/// failures arrive as stream errors, so the stream path reaches this as
/// much as a failed `send` does.
///
/// Two fixes exist, each applied at most once per request: a model that
/// refuses a system message switches its notes to text, and a prompt the
/// provider refused as too long is compacted.
#[allow(clippy::too_many_arguments)]
async fn recover_without_content(
    err: &anyhow::Error,
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    context: &dyn ContextPolicy,
    compaction: &CompactionContext<'_>,
    sent_note_render: rb_providers::NoteRender,
    note_render_retried: &mut bool,
    compacted_for_request: &mut bool,
) -> Result<FailureRecovery> {
    // The model takes no system messages after all: its notes render as
    // text from now on, and the request goes again.
    if sent_note_render == rb_providers::NoteRender::System
        && !*note_render_retried
        && notes::system_role_refused(err)
    {
        *note_render_retried = true;
        tracing::info!(
            model = compaction.session_model,
            "the model refused a system message: notes go as text"
        );
        session.note_render.insert(
            compaction.session_model.to_string(),
            rb_providers::NoteRender::Text,
        );
        store.save(session).await?;
        return Ok(FailureRecovery::SendAgain);
    }
    // Too long for the window: compact and send once more.
    if context.compacts_on_overflow()
        && !*compacted_for_request
        && rb_providers::error::is_context_overflow(err)
    {
        *compacted_for_request = true;
        match context
            .compact(compaction, session, CompactionTrigger::Overflow, None)
            .await?
        {
            CompactionOutcome::Compacted | CompactionOutcome::Cleared => {
                return Ok(FailureRecovery::SendAgain);
            }
            CompactionOutcome::Cancelled => return Ok(FailureRecovery::Cancelled),
            CompactionOutcome::NothingToCompact
            | CompactionOutcome::Skipped(_)
            | CompactionOutcome::Failed(_) => {}
        }
    }
    Ok(FailureRecovery::Report)
}

/// How many times the model has answered since the user's last message. Tool
/// results carry their own role, so only a message from the user starts a new
/// count.
fn answers_this_turn(messages: &[TranscriptMessage]) -> u32 {
    let answers = messages
        .iter()
        .rev()
        .take_while(|message| message.role != Role::User)
        .filter(|message| message.role == Role::Assistant)
        .count();
    u32::try_from(answers).unwrap_or(u32::MAX)
}

/// True iff the token exists and the cancel flag is set. Tokens are
/// optional so test paths and callers without a cancel UI keep
/// working without wiring one up.
fn is_cancelled(token: &Option<CancellationToken>) -> bool {
    token
        .as_ref()
        .map(CancellationToken::is_cancelled)
        .unwrap_or(false)
}

/// The `stop_reason` of `turn.complete` for how a turn ended.
fn outcome_label(result: &Result<TurnOutcome>) -> String {
    match result {
        Ok(TurnOutcome::Completed { stop_reason }) => stop_reason_label(stop_reason),
        Ok(TurnOutcome::Cancelled) => "cancelled".to_string(),
        Ok(TurnOutcome::AwaitingApproval { .. }) => "approval_needed".to_string(),
        Err(_) => "error".to_string(),
    }
}

/// A short code for the error that ended a turn.
fn error_code(err: &anyhow::Error) -> &'static str {
    use rb_providers::error::{ProviderError, ProviderErrorKind};
    match err.downcast_ref::<ProviderError>().map(|e| e.kind) {
        Some(ProviderErrorKind::RateLimited) => "rate_limited",
        Some(ProviderErrorKind::Overloaded) => "overloaded",
        Some(ProviderErrorKind::Server) => "server",
        Some(ProviderErrorKind::Connection) => "connection",
        Some(ProviderErrorKind::IdleTimeout) => "idle_timeout",
        Some(ProviderErrorKind::Auth) => "auth",
        Some(ProviderErrorKind::Fatal) => "fatal",
        None => "error",
    }
}

/// The tag a failed turn carries to its clients: the `code` of the error
/// event and the `failure_kind` of the turn's result.
pub fn failure_kind(err: &anyhow::Error) -> FailureKind {
    use rb_providers::error::{ProviderError, ProviderErrorKind};
    let Some(provider) = err.downcast_ref::<ProviderError>() else {
        return FailureKind::Internal;
    };
    if provider.is_context_overflow() {
        return FailureKind::ContextOverflow;
    }
    match provider.kind {
        ProviderErrorKind::Auth => FailureKind::AuthError,
        ProviderErrorKind::RateLimited => FailureKind::RateLimited,
        ProviderErrorKind::Overloaded
        | ProviderErrorKind::Server
        | ProviderErrorKind::Connection
        | ProviderErrorKind::IdleTimeout
        | ProviderErrorKind::Fatal => FailureKind::ProviderError,
    }
}

/// Whether sending a message again can fix the failure that ended a turn:
/// the provider was busy, throttled or unreachable.
pub fn is_retryable(err: &anyhow::Error) -> bool {
    err.downcast_ref::<rb_providers::error::ProviderError>()
        .is_some_and(|provider| provider.kind.is_transient())
}

pub(crate) fn stop_reason_label(reason: &StopReason) -> String {
    match reason {
        StopReason::EndTurn => "end_turn".to_string(),
        StopReason::ToolUse => "tool_use".to_string(),
        StopReason::MaxTokens => "max_tokens".to_string(),
        StopReason::PauseTurn => "pause_turn".to_string(),
        StopReason::Other(s) => s.clone(),
    }
}

/// The reasoning effort for one request: the session's own choice, then the
/// active agent definition's, then the model's `default_effort` from the
/// user's Lua, then `default` (the config). The model's rules then bound it.
fn effective_reasoning_effort(
    session: &SessionRecord,
    active_agent: Option<&AgentDefinition>,
    default: ReasoningEffort,
    policy: Option<&rb_providers::models::overrides::EffortPolicy>,
) -> ReasoningEffort {
    let chosen = session
        .reasoning_effort
        .or_else(|| active_agent.and_then(|agent| agent.model.reasoning_effort))
        .or_else(|| policy.and_then(|p| p.default_effort))
        .unwrap_or(default);
    policy.map_or(chosen, |p| p.apply(chosen))
}
