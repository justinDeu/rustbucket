//! Runs one tool call and records its result.
//!
//! Every path that executes a registered tool goes through
//! [`ToolExecutor::run_in_order`]: a call the permission engine allowed
//! outright, and a call the user approved after the turn paused. One
//! function means one set of guarantees on both: the `tool.call` and
//! `tool.result` hooks fire, the turn's cancel token is watched, oversized
//! output is capped and spilled, and a `tool_result` always lands in the
//! transcript.

use crate::hooks::{Hooks, notify_added};
use crate::images::ImageIngest;
use crate::session::SessionLog;
use crate::session::SessionRecord;
use crate::tool_facts::{
    CallSite, call_descriptor, category_label, invalid_input, judged_descriptor, tool_call_ctx,
};
use crate::tool_output_cap::cap_tool_output;
use crate::turn::{EditedInput, EventSink};
use anyhow::Result;
use rb_schema::event::TurnEvent;
use rb_schema::hook::{
    ApprovalItemCtx, ApprovalRequestCtx, ApprovalVerdict, GateLabel, HookEvent, PatchMark,
    ToolCheckCtx, ToolCheckVerdict, ToolResultCtx, ToolResultPatch, ToolRunCtx, ToolVerdict,
};
use rb_schema::tool::ToolDescriptor;
use rb_schema::transcript::{ContentBlock, ImageRef, Role, TranscriptMessage};
use rb_tools::exec::Exec;
use rb_tools::live_output::DeltaSink;
use rb_tools::scope::{PathAccess, ScopeNeed, ScopeRoots};
use rb_tools::{
    AskInfo, Concurrency, GateCall, GateContext, GateDecision, Tool, ToolContext, ToolGate,
    ToolImage, ToolOutput, ToolSet, ToolState,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// How long a running tool gets to wind down after the turn is cancelled
/// before the call is abandoned. A tool that watches the token (`shell`)
/// returns well inside this with its partial output. The bound is for a tool
/// that does not watch it.
const CANCEL_GRACE: Duration = Duration::from_secs(2);

/// A tool state entry that replaces [`CANCEL_GRACE`] for the session's calls.
/// The host puts it in only to test an abandoned call without waiting out the
/// grace.
#[derive(Clone, Copy)]
pub struct CancelGrace(pub Duration);

/// Result body for a call abandoned because the tool was still running when
/// [`CANCEL_GRACE`] ran out.
const ABANDONED_TOOL_RESULT: &str = "Tool call interrupted: the turn was cancelled while this \
     tool was still running. It may have completed only in part.";

const LIFECYCLE_PAUSED_TOOL_RESULT: &str = "rustbucket paused this unstarted tool call for daemon reload. Nothing ran. Retry after reload if it is still needed.";

/// Result body for a call that was allowed as read-only over paths that no
/// longer resolve the way they did when the batch was classified.
const READ_ONLY_STALE: &str = "Tool call not run: it was allowed as a read-only command, but \
     what its path arguments resolve to has changed since the batch was classified, so the \
     read-only vouch no longer holds. Retry the command so it is judged again.";

#[derive(Clone)]
struct LifecycleStop(Arc<std::sync::atomic::AtomicBool>);

/// The per-turn resources a tool call runs against. Built once per turn by
/// the agent loop and borrowed for each call.
pub struct ToolExecutor<'a> {
    pub tools: &'a ToolSet,
    /// The session's hooks: `tool.call` and `tool.result` fire around every
    /// call.
    pub hooks: &'a dyn Hooks,
    /// Judges the input a `tool.call` hook rewrote, as it judged the
    /// original.
    pub gate: &'a dyn ToolGate,
    /// The permission mode the gate judges in.
    pub mode: &'a str,
    pub live_mode: Option<&'a (dyn Fn() -> String + Send + Sync)>,
    pub live_policy_key: Option<&'a (dyn Fn() -> String + Send + Sync)>,
    /// The session queue's authority revision: only review verdicts record
    /// it, so a steer defers the call it reviewed and refuses nothing else.
    pub live_auth_revision: Option<&'a (dyn Fn() -> u64 + Send + Sync)>,
    /// The user turn the calls belong to.
    pub turn_id: &'a str,
    pub store: &'a dyn SessionLog,
    pub sink: &'a EventSink,
    pub cwd: &'a Path,
    pub cancel: Option<&'a CancellationToken>,
    /// Cap on output chars kept in the transcript. Zero disables the cap.
    pub max_tool_result_chars: usize,
    /// Where this session's oversized output is spilled. The same directory
    /// is handed to the tool as readable, so `read_file` can page a spilled
    /// result back in.
    pub spill_dir: PathBuf,
    /// The session's workspace roots, with the spill directory readable.
    pub scope: ScopeRoots,
    /// What every call gets as its state: the session's, plus the
    /// `JobsHandle` of a run that may start jobs and the session's `Exec`. A
    /// child agent's run has no `JobsHandle`: a job outlives the turn that
    /// started it, and a child's session is gone when its turn ends.
    pub state: ToolState,
    /// The name of the agent definition the session runs as, for a child
    /// agent.
    pub agent: Option<String>,
    /// Where the images a tool returns are stored and what they are shrunk
    /// to. `None` for a run with no session directory: such an image is
    /// reported in the result's text and attached nowhere.
    pub images: Option<ImageIngest>,
    /// What `tool.call` hooks changed about host tool calls that have not
    /// recorded their results yet, by tool use id.
    pub host_marks: std::sync::Mutex<std::collections::HashMap<String, Vec<PatchMark>>>,
    /// Set once a call's output asked the turn to stop
    /// ([`ToolOutput::stop_turn`]). Read at the batch boundary: the results
    /// are recorded, and no further request is made.
    pub(crate) stop: Arc<std::sync::atomic::AtomicBool>,
    /// The call a tool parked the turn on ([`ToolOutput::park`]), read at
    /// the batch boundary.
    pub(crate) parked: Arc<std::sync::Mutex<Option<String>>>,
}

/// Let the `tool.check` hooks tighten what the gate decided about a call.
async fn tighten_by_hooks(
    hooks: &dyn Hooks,
    site: &CallSite<'_>,
    descriptor: &ToolDescriptor,
    name: &str,
    id: &str,
    input: &serde_json::Value,
    decision: GateDecision,
) -> GateDecision {
    if !hooks.wants(HookEvent::ToolCheck) {
        return decision;
    }
    let (label, reason, rule) = match &decision {
        GateDecision::Allow { .. } => (GateLabel::Allow, None, None),
        GateDecision::Ask(ask) => (
            GateLabel::Ask,
            ask.reason.clone(),
            ask.matched_rules.first().cloned(),
        ),
        GateDecision::Deny { reason } => (GateLabel::Deny, Some(reason.clone()), None),
    };
    let ctx = ToolCheckCtx {
        call: tool_call_ctx(site, descriptor, name, id, input),
        decision: label,
        reason,
        rule,
    };
    match hooks.tool_check(&ctx).await {
        ToolCheckVerdict::Keep => decision,
        ToolCheckVerdict::Deny { reason } => match decision {
            GateDecision::Deny { .. } => decision,
            _ => GateDecision::Deny { reason },
        },
        ToolCheckVerdict::Ask { reason } => match decision {
            GateDecision::Allow { settled, .. } => GateDecision::Ask(AskInfo {
                origin: rb_tools::AskOrigin::Hook,
                standing: true,
                checkpoint: None,
                reason: Some(reason),
                matched_rules: Vec::new(),
                tool_asked: true,
                scope: Vec::new(),
                settled,
                auto_review: None,
            }),
            GateDecision::Ask(mut ask) => {
                // An explicit checkpoint must not be treated as the mode's
                // default Ask, even when the hook did not change the label.
                ask.origin = rb_tools::AskOrigin::Hook;
                ask.reason = Some(reason);
                GateDecision::Ask(ask)
            }
            other => other,
        },
    }
}

/// What the permission layer and the hooks say about a call the harness makes
/// on a model's behalf, from inside another tool's run: `agent_send` resuming
/// a finished child as the `spawn` tool would. The gate decides, the
/// `tool.check` hooks may tighten it and the `tool.call` hooks may refuse it.
/// Nothing runs, and nobody can be asked from inside a running call, so a
/// call that would ask is refused too, with the reason the user would see.
/// `agent` is the agent definition the session runs as, which hook filters
/// match. `Err` is the reason the model reads.
#[allow(clippy::too_many_arguments)]
pub async fn judge_proxied_call(
    gate: &dyn ToolGate,
    hooks: &dyn Hooks,
    descriptor: &ToolDescriptor,
    session_id: &str,
    mode: &str,
    cwd: &Path,
    scope: &ScopeRoots,
    agent: Option<&str>,
    id: &str,
    name: &str,
    input: &serde_json::Value,
) -> std::result::Result<(), String> {
    let call = GateCall {
        name,
        descriptor,
        input,
    };
    let ctx = GateContext {
        session_id,
        mode,
        cwd,
        scope,
    };
    let decision = gate.check(&call, &ctx).await.map_err(|e| e.to_string())?;
    let site = CallSite {
        session_id,
        turn_id: "",
        mode: std::borrow::Cow::Borrowed(mode),
        cwd,
        agent,
    };
    match tighten_by_hooks(hooks, &site, descriptor, name, id, input, decision).await {
        GateDecision::Allow { .. } => {}
        GateDecision::Deny { reason } => return Err(reason),
        GateDecision::Ask(ask) => {
            return Err(format!(
                "{name} needs approval here ({}), and nobody can be asked from inside this call",
                ask.reason.as_deref().unwrap_or("approval required")
            ));
        }
    }
    if !hooks.wants(HookEvent::ToolCall) {
        return Ok(());
    }
    let ctx = ToolRunCtx {
        call: tool_call_ctx(&site, descriptor, name, id, input),
        approved: false,
    };
    match hooks.tool_call_marked(&ctx).await.0 {
        ToolVerdict::Proceed => Ok(()),
        ToolVerdict::Deny { reason } => Err(reason),
        ToolVerdict::Replace { output, .. } => Err(output),
        ToolVerdict::Rewrite { .. } => Err(format!(
            "a tool.call hook rewrites {name} calls, which cannot be applied here"
        )),
    }
}

/// The file extension an image's bytes are saved under.
fn image_extension(media_type: &str) -> &'static str {
    match media_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/bmp" => "bmp",
        _ => "bin",
    }
}

/// One call the permission layer let through: its id, tool, input, and the
/// directories outside the workspace settled for it.
#[derive(Clone, Copy)]
pub(crate) struct Call<'c> {
    pub(crate) id: &'c str,
    pub(crate) name: &'c str,
    pub(crate) input: &'c serde_json::Value,
    pub(crate) settled: &'c [ScopeNeed],
    /// The gate allowed the call as a proven read-only shell line: repo
    /// programs are turned off for the run, whatever the mode says.
    pub(crate) repo_programs_off: bool,
    /// The call passed an approval: it runs in the continuation of a turn
    /// that paused on one.
    pub(crate) approved: bool,
    pub(crate) reviewed: Option<&'c crate::auto::ReviewedCall>,
    /// The policy key at the gate's decision (the mode, and for a child the
    /// ancestors' policies). If preparation yields across a policy change,
    /// the call must not run on that now-stale auto-allow. The owner's
    /// input revision is deliberately absent: a steer is not a policy
    /// change, and only a review verdict may be deferred for one.
    pub(crate) judged_mode: Option<&'c str>,
    /// The user edited the input at the approval: `input` is their version.
    pub(crate) edited: Option<&'c EditedInput>,
}

/// A call's output as it is recorded, after the cap and the hooks.
pub(crate) struct Settled {
    pub(crate) output: String,
    pub(crate) is_error: bool,
    /// What a hook left for the user. The model never sees it.
    pub(crate) annotation: Option<String>,
    /// What each `tool.result` hook changed.
    pub(crate) marks: Vec<PatchMark>,
}

/// What the permission layer decided about a call made outside a turn.
#[derive(Debug, PartialEq, Eq)]
pub enum Judgement {
    /// The call may run. `settled` lists the directories outside the
    /// workspace it may use, and `repo_programs_off` says the gate proved
    /// the shell line read-only, so the run turns repo programs off.
    Run {
        settled: Vec<ScopeNeed>,
        repo_programs_off: bool,
    },
    /// A person must decide. What an answer opens is in the [`AskInfo`].
    Ask(AskInfo),
    /// The call is refused. The reason is the result the caller reads.
    Refuse { reason: String },
}

/// The result of a call run with [`ToolExecutor::run_detached`].
#[derive(Debug)]
pub struct DetachedResult {
    /// The input the call ran with: the hooks may have rewritten it.
    pub input: serde_json::Value,
    pub output: String,
    pub is_error: bool,
    /// What the UI draws beside the text. The model never sees it.
    pub display: Option<serde_json::Value>,
    /// The ids of the hooks that changed the call or its result.
    pub modified_by: Vec<String>,
    /// The pictures the call returned, stored in the session's blob store.
    pub images: Vec<ImageRef>,
}

/// What becomes of one call once the `tool.call` hooks have run.
enum Step<'t> {
    /// The call does not run and its result is this error.
    Refused {
        reason: String,
        input: serde_json::Value,
    },
    /// A hook supplied the result: the call does not run.
    Supplied {
        tool: &'t Arc<dyn Tool>,
        output: ToolOutput,
        input: serde_json::Value,
    },
    /// The call runs, with the input as the hooks left it.
    Run {
        tool: &'t Arc<dyn Tool>,
        input: serde_json::Value,
        settled: Vec<ScopeNeed>,
        repo_programs_off: bool,
    },
}

impl ToolExecutor<'_> {
    /// Whether a call of this turn asked the turn to stop
    /// ([`ToolOutput::stop_turn`]). Once set it stays set: the turn ends at
    /// the next batch boundary, whatever else the batch held.
    pub fn asked_to_stop(&self) -> bool {
        self.stop.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The call a tool of this turn parked it on ([`ToolOutput::park`]).
    pub fn parked_call(&self) -> Option<String> {
        self.parked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn with_lifecycle_stop(
        mut self,
        stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Self {
        if let Some(stop) = stop {
            self.state.insert(LifecycleStop(stop));
        }
        self
    }

    /// Run `calls` in the order the model made them and append their results
    /// to `session`. The caller has already decided the calls may run. Each
    /// run of consecutive calls to a [`Concurrency::Shared`] tool goes at the
    /// same time. Once the turn
    /// is cancelled no further call starts: the caller answers those.
    pub(crate) async fn run_in_order(
        &self,
        session: &mut SessionRecord,
        calls: &[Call<'_>],
    ) -> Result<()> {
        let mut start = 0;
        while start < calls.len() {
            if self.cancel.is_some_and(CancellationToken::is_cancelled) {
                break;
            }
            if self
                .state
                .get::<LifecycleStop>()
                .is_some_and(|stop| stop.0.load(std::sync::atomic::Ordering::Acquire))
            {
                for call in &calls[start..] {
                    record_tool_outcome(
                        session,
                        self.store,
                        self.sink,
                        call.id,
                        call.name,
                        call.input,
                        LIFECYCLE_PAUSED_TOOL_RESULT.into(),
                        true,
                    )
                    .await?;
                }
                break;
            }
            let shared = calls[start..]
                .iter()
                .take_while(|call| self.is_shared(call.name))
                .count();
            let end = start + shared.max(1);
            self.run_together(session, &calls[start..end]).await?;
            start = end;
        }
        Ok(())
    }

    /// What the permission layer says about call `name` with `input`, for a
    /// host that runs calls outside a turn. The gate decides, then the
    /// `tool.check` hooks may tighten it, and for a call that asks, the
    /// `approval.requested` hooks may refuse the question. Nothing runs.
    pub async fn judge(
        &self,
        session_id: &str,
        id: &str,
        name: &str,
        input: &serde_json::Value,
    ) -> Judgement {
        let Some(tool) = self.tools.get(name) else {
            return Judgement::Refuse {
                reason: format!("unknown tool: {name}"),
            };
        };
        // A turn normalizes a call as it arrives, so a call from outside is
        // judged the way a model's is: defaults filled before the check.
        let mut input = input.clone();
        tool.normalize_input(&mut input);
        let input = &input;
        if let Some(reason) = invalid_input(tool.as_ref(), name, input) {
            return Judgement::Refuse { reason };
        }
        let descriptor = match call_descriptor(tool.as_ref(), id, input).await {
            Ok(descriptor) => descriptor,
            Err(reason) => return Judgement::Refuse { reason },
        };
        let call = GateCall {
            name,
            descriptor: &descriptor,
            input,
        };
        let mode = self
            .live_mode
            .map_or_else(|| self.mode.to_string(), |get| get());
        let ctx = GateContext {
            session_id,
            mode: &mode,
            cwd: self.cwd,
            scope: &self.scope,
        };
        let decision = match self.gate.check(&call, &ctx).await {
            Ok(decision) => {
                self.check_hooks(tool, name, id, input, session_id, decision)
                    .await
            }
            Err(e) => {
                return Judgement::Refuse {
                    reason: e.to_string(),
                };
            }
        };
        match decision {
            GateDecision::Allow {
                settled,
                repo_programs_off,
            } => Judgement::Run {
                settled,
                repo_programs_off,
            },
            GateDecision::Deny { reason } => Judgement::Refuse { reason },
            GateDecision::Ask(ask) => {
                if !self.hooks.wants(HookEvent::ApprovalRequested) {
                    return Judgement::Ask(ask);
                }
                let ctx = ApprovalRequestCtx {
                    session_id: session_id.to_string(),
                    items: vec![ApprovalItemCtx {
                        tool_use_id: id.to_string(),
                        tool: name.to_string(),
                        input: input.clone(),
                        reason: ask
                            .reason
                            .clone()
                            .unwrap_or_else(|| "approval required".to_string()),
                        category: category_label(tool.descriptor().category).to_string(),
                    }],
                };
                match self.hooks.approval_requested(&ctx).await {
                    ApprovalVerdict::Deny { reason } => Judgement::Refuse { reason },
                    _ => Judgement::Ask(ask),
                }
            }
        }
    }

    /// Let the `tool.check` hooks tighten what the gate decided. They can turn
    /// an allow into an ask or a deny, or an ask into a deny. They never
    /// loosen it.
    pub(crate) async fn check_hooks(
        &self,
        tool: &Arc<dyn Tool>,
        name: &str,
        id: &str,
        input: &serde_json::Value,
        session_id: &str,
        decision: GateDecision,
    ) -> GateDecision {
        if !self.hooks.wants(HookEvent::ToolCheck) {
            return decision;
        }
        tighten_by_hooks(
            self.hooks,
            &self.site(session_id),
            &*judged_descriptor(tool.as_ref(), id, input).await,
            name,
            id,
            input,
            decision,
        )
        .await
    }

    /// Run one call that the permission layer let through, and settle its
    /// output (cap, `tool.call` and `tool.result` hooks), without recording
    /// it in a transcript: the call of a host that runs tools outside a turn.
    /// `settled` is what [`ToolExecutor::judge`] settled, and `approved` says
    /// a person answered yes to it. The caller records the result, when
    /// there is a transcript to record it in, with [`record_tool_result`].
    /// `judged_mode` is the policy key of an auto-allow, captured before
    /// judging; explicit approvals pass `None` and remain valid across mode
    /// switches.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_detached(
        &self,
        session_id: &str,
        id: &str,
        name: &str,
        input: &serde_json::Value,
        settled: &[ScopeNeed],
        repo_programs_off: bool,
        approved: bool,
        judged_mode: Option<&str>,
        reviewed: Option<&crate::auto::ReviewedCall>,
    ) -> DetachedResult {
        let call = Call {
            id,
            name,
            input,
            settled,
            repo_programs_off,
            approved,
            reviewed,
            judged_mode,
            edited: None,
        };
        let (mut step, mut marks) = self.prepare(&call, session_id).await;
        self.validate_review(&call, session_id, &mut step).await;
        self.refuse_stale(&call, &mut step);
        let (tool, output, elapsed, input) = match step {
            Step::Refused { reason, input } => {
                let modified_by = self.report_patches(id, &marks);
                return DetachedResult {
                    input,
                    output: reason,
                    is_error: true,
                    display: None,
                    modified_by,
                    images: Vec::new(),
                };
            }
            Step::Supplied {
                tool,
                output,
                input,
            } => (tool, output, Duration::ZERO, input),
            Step::Run {
                tool,
                input,
                settled,
                repo_programs_off,
            } => {
                let started = Instant::now();
                let mut output = self
                    .run_tool(
                        tool.as_ref(),
                        session_id,
                        id,
                        &input,
                        &settled,
                        repo_programs_off,
                    )
                    .await;
                self.mark_reviewed(&call, &mut output);
                (tool, output, started.elapsed(), input)
            }
        };
        let ToolOutput {
            text,
            is_error,
            display,
            images,
            // A call outside a turn has no turn to stop or park.
            stop_turn: _,
            park: _,
        } = output;
        let settled = self
            .settle_output(
                session_id,
                &*judged_descriptor(tool.as_ref(), id, &input).await,
                name,
                id,
                &input,
                text,
                is_error,
                elapsed,
            )
            .await;
        marks.extend(settled.marks);
        let modified_by = self.report_patches(id, &marks);
        self.announce(settled.annotation);
        let mut text = settled.output;
        let images = self.attach_images(id, images, &mut text).await;
        DetachedResult {
            input,
            output: text,
            is_error: settled.is_error,
            display,
            modified_by,
            images,
        }
    }

    /// Who runs the calls, for the contexts hooks get.
    pub(crate) fn site<'s>(&'s self, session_id: &'s str) -> CallSite<'s> {
        CallSite {
            session_id,
            turn_id: self.turn_id,
            mode: self.live_mode.map_or_else(
                || std::borrow::Cow::Borrowed(self.mode),
                |get| std::borrow::Cow::Owned(get()),
            ),
            cwd: self.cwd,
            agent: self.agent.as_deref(),
        }
    }

    /// Whether calls of `name` may run beside each other.
    pub(crate) fn is_shared(&self, name: &str) -> bool {
        self.tools
            .get(name)
            .is_some_and(|tool| tool.descriptor().concurrency == Concurrency::Shared)
    }

    /// Decide what becomes of `call`: the `tool.call` hooks may refuse it,
    /// supply its result or change its input. Returns what each hook
    /// changed, too.
    async fn prepare<'t>(
        &'t self,
        call: &Call<'_>,
        session_id: &str,
    ) -> (Step<'t>, Vec<PatchMark>) {
        let Some(tool) = self.tools.get(call.name) else {
            let step = Step::Refused {
                reason: format!("unknown tool: {}", call.name),
                input: call.input.clone(),
            };
            return (step, Vec::new());
        };
        // A tool that works its facts out of the input does so for this call
        // here at the latest, and runs what it worked out. A call approved
        // earlier was judged before the approval, perhaps by another process.
        let descriptor = match call_descriptor(tool.as_ref(), call.id, call.input).await {
            Ok(descriptor) => descriptor,
            Err(reason) => {
                let step = Step::Refused {
                    reason,
                    input: call.input.clone(),
                };
                return (step, Vec::new());
            }
        };
        // Working out a call's facts parses its shell line and its paths. No
        // hook listening means no one needs them.
        if !self.hooks.wants(HookEvent::ToolCall) {
            let step = Step::Run {
                tool,
                input: call.input.clone(),
                settled: call.settled.to_vec(),
                repo_programs_off: call.repo_programs_off,
            };
            return (step, Vec::new());
        }
        let ctx = ToolRunCtx {
            call: tool_call_ctx(
                &self.site(session_id),
                &descriptor,
                call.name,
                call.id,
                call.input,
            ),
            approved: call.approved,
        };
        let (verdict, marks) = self.hooks.tool_call_marked(&ctx).await;
        let step = match verdict {
            ToolVerdict::Proceed => Step::Run {
                tool,
                input: call.input.clone(),
                settled: call.settled.to_vec(),
                repo_programs_off: call.repo_programs_off,
            },
            ToolVerdict::Deny { reason } => Step::Refused {
                reason,
                input: call.input.clone(),
            },
            ToolVerdict::Replace { output, is_error } => Step::Supplied {
                tool,
                output: ToolOutput {
                    text: output,
                    is_error,
                    display: None,
                    images: Vec::new(),
                    stop_turn: false,
                    park: false,
                },
                input: call.input.clone(),
            },
            ToolVerdict::Rewrite { input } => {
                // The changed call is a new call: the gate judges it again,
                // and only what it settles opens. The hooks do not run for
                // it a second time.
                match self
                    .rejudge(tool.as_ref(), call.name, call.id, &input, session_id)
                    .await
                {
                    Ok((settled, repo_programs_off)) => Step::Run {
                        tool,
                        input,
                        settled,
                        repo_programs_off,
                    },
                    Err(reason) => Step::Refused { reason, input },
                }
            }
        };
        (step, marks)
    }

    /// Tell the clients what each hook changed about call `id`, and the
    /// hooks which of them did. Returns the ids of the hooks, each once, in
    /// the order they changed it: the result's `modified_by`.
    pub(crate) fn report_patches(&self, id: &str, marks: &[PatchMark]) -> Vec<String> {
        let mut owners: Vec<String> = Vec::new();
        for mark in marks {
            let event = match mark.change {
                rb_schema::hook::PatchChange::Input | rb_schema::hook::PatchChange::Result => {
                    "tool.call"
                }
                _ => "tool.result",
            };
            self.sink.send(TurnEvent::HookPatched {
                tool_use_id: id.to_string(),
                event: event.to_string(),
                owner: mark.owner.clone(),
                change: mark.change,
            });
            if !owners.contains(&mark.owner) {
                owners.push(mark.owner.clone());
            }
        }
        if owners.len() > 1 {
            self.hooks.patched_by(id, &owners);
        }
        owners
    }

    /// Judge the input a hook rewrote. A call that now needs approval is
    /// refused: the turn is mid-run and the user approved another input.
    async fn rejudge(
        &self,
        tool: &dyn Tool,
        name: &str,
        id: &str,
        input: &serde_json::Value,
        session_id: &str,
    ) -> std::result::Result<(Vec<ScopeNeed>, bool), String> {
        // A hook's input did not pass through the normalizing a model's call
        // does as it arrives.
        let mut input = input.clone();
        tool.normalize_input(&mut input);
        let input = &input;
        if let Some(reason) = invalid_input(tool, name, input) {
            return Err(reason);
        }
        let descriptor = call_descriptor(tool, id, input).await?;
        let call = GateCall {
            name,
            descriptor: &descriptor,
            input,
        };
        let mode = self
            .live_mode
            .map_or_else(|| self.mode.to_string(), |get| get());
        let ctx = GateContext {
            session_id,
            mode: &mode,
            cwd: self.cwd,
            scope: &self.scope,
        };
        match self.gate.check(&call, &ctx).await {
            Ok(GateDecision::Allow {
                settled,
                repo_programs_off,
            }) => Ok((settled, repo_programs_off)),
            Ok(GateDecision::Deny { reason }) => Err(reason),
            Ok(GateDecision::Ask(ask)) => {
                let mut message = String::from(
                    "Tool call refused: a hook changed its input, and the changed call \
                     needs approval. It did not run.",
                );
                if let Some(reason) = ask.reason {
                    message.push_str(&format!(" Policy reason: {reason}"));
                }
                Err(message)
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// Run `calls` at the same time and record each result, in order. The
    /// `tool.call` hooks fire first, in order, and a refused call does not
    /// run.
    ///
    /// Always records exactly one `tool_result` per call: the tool's output,
    /// its error, a hook's refusal or supplied result, or an interruption
    /// notice. `Err` means only that the session could not be saved.
    async fn run_together(&self, session: &mut SessionRecord, calls: &[Call<'_>]) -> Result<()> {
        let session_id = session.id.clone();

        let mut steps: Vec<Step<'_>> = Vec::with_capacity(calls.len());
        let mut call_marks: Vec<Vec<PatchMark>> = Vec::with_capacity(calls.len());
        for call in calls {
            let (step, marks) = self.prepare(call, &session_id).await;
            steps.push(step);
            call_marks.push(marks);
        }

        // Preparation may await tool facts or hooks. If a mode was tightened
        // while it yielded, do not launch calls authorized by the old mode.
        for (call, step) in calls.iter().zip(&mut steps) {
            self.validate_review(call, &session_id, step).await;
        }
        for (call, step) in calls.iter().zip(&mut steps) {
            self.validate_read_only(call, &session_id, step).await;
        }
        for (call, step) in calls.iter().zip(&mut steps) {
            self.refuse_stale(call, step);
        }

        // A reviewed `shell` call about to run has now seen every write its
        // review listed: they leave the next review's written-paths list.
        // The mark stops before this batch's own message: a write ordered
        // after the reviewed exec in the same batch lands once the exec has
        // run, and no reviewer has seen it yet.
        if calls.iter().zip(&steps).any(|(call, step)| {
            call.reviewed.is_some() && call.name == "shell" && matches!(step, Step::Run { .. })
        }) && let Some(seen) = self.state.get::<crate::auto::WritesSeenThrough>()
            && let Some(mark) = session.messages.iter().rposition(|message| {
                message.content.iter().any(|block| {
                    matches!(block, ContentBlock::ToolUse { id, .. }
                            if calls.iter().any(|call| call.id == id))
                })
            })
        {
            seen.mark(mark);
        }

        let runs = calls.iter().zip(&steps).filter_map(|(call, step)| {
            let Step::Run {
                tool,
                input,
                settled,
                repo_programs_off,
            } = step
            else {
                return None;
            };
            Some(async {
                let started = Instant::now();
                let mut output = self
                    .run_tool(
                        tool.as_ref(),
                        &session_id,
                        call.id,
                        input,
                        settled,
                        *repo_programs_off,
                    )
                    .await;
                self.mark_reviewed(call, &mut output);
                (output, started.elapsed())
            })
        });
        let mut outputs = futures_util::future::join_all(runs).await.into_iter();

        for ((call, step), mut marks) in calls.iter().zip(steps).zip(call_marks) {
            let (tool, output, elapsed, input) = match step {
                Step::Refused { reason, input } => {
                    let modified_by = self.report_patches(call.id, &marks);
                    self.record(
                        session,
                        call.id,
                        call.name,
                        &input,
                        reason,
                        true,
                        None,
                        modified_by,
                        Vec::new(),
                    )
                    .await?;
                    continue;
                }
                Step::Supplied {
                    tool,
                    output,
                    input,
                } => (tool, output, Duration::ZERO, input),
                Step::Run { tool, input, .. } => {
                    let (output, elapsed) = outputs.next().expect("one output per call that ran");
                    (tool, output, elapsed, input)
                }
            };
            let ToolOutput {
                text: output,
                is_error,
                display,
                images,
                stop_turn,
                park,
            } = output;
            if stop_turn {
                self.stop.store(true, std::sync::atomic::Ordering::Release);
            }
            if park {
                *self.parked.lock().unwrap_or_else(|e| e.into_inner()) = Some(call.id.to_string());
            }
            // The model made one call and the user ran another. It reads
            // so in the result, since its own call is what the transcript
            // keeps.
            let output = match call.edited {
                Some(edited) => format!("{}\n\n{output}", crate::turn::edited_note(edited)),
                None => output,
            };
            let settled = self
                .settle_output(
                    &session_id,
                    &*judged_descriptor(tool.as_ref(), call.id, &input).await,
                    call.name,
                    call.id,
                    &input,
                    output,
                    is_error,
                    elapsed,
                )
                .await;
            marks.extend(settled.marks);
            let modified_by = self.report_patches(call.id, &marks);
            let mut text = settled.output;
            let images = self.attach_images(call.id, images, &mut text).await;
            self.record(
                session,
                call.id,
                call.name,
                &input,
                text,
                settled.is_error,
                display,
                modified_by,
                images,
            )
            .await?;
            self.announce(settled.annotation);
        }
        Ok(())
    }

    /// What a call's output becomes before it is recorded: capped, shown to
    /// the `tool.result` hooks and patched by them. Returns the text and the
    /// error flag to record, the note a hook left for the user, and what each
    /// hook changed.
    #[allow(clippy::too_many_arguments)]
    async fn settle_output(
        &self,
        session_id: &str,
        descriptor: &ToolDescriptor,
        name: &str,
        id: &str,
        input: &serde_json::Value,
        output: String,
        is_error: bool,
        elapsed: Duration,
    ) -> Settled {
        // Cap before anything else sees it: hooks, transcript, IPC events,
        // and persistence must all agree on the same (possibly truncated)
        // text.
        let capped = cap_tool_output(&output, self.max_tool_result_chars, &self.spill_dir, id);
        let truncated = capped != output;

        let patch = if self.hooks.wants(HookEvent::ToolResult) {
            self.hooks
                .tool_result(&ToolResultCtx {
                    call: tool_call_ctx(&self.site(session_id), descriptor, name, id, input),
                    output: capped.clone(),
                    is_error,
                    duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                    truncated,
                    modified_by: Vec::new(),
                })
                .await
        } else {
            ToolResultPatch::default()
        };
        let (mut output, is_error) = patch.apply(&capped, is_error);
        if patch.output.is_some() || patch.append.is_some() {
            // What a hook wrote obeys the same cap as what a tool wrote. It
            // spills under its own name: the file the first cap wrote holds
            // what the tool produced, and a hook must not overwrite it.
            output = cap_tool_output(
                &output,
                self.max_tool_result_chars,
                &self.spill_dir,
                &format!("{id}.patched"),
            );
        }
        Settled {
            output,
            is_error,
            annotation: patch.annotation,
            marks: patch.marks,
        }
    }

    /// Show the user a note a `tool.result` hook left. The model never sees
    /// it.
    fn announce(&self, note: Option<String>) {
        if let Some(note) = note {
            self.sink.send(TurnEvent::MessageAdded {
                message: TranscriptMessage::system_text(note),
            });
        }
    }

    // Only the execution branch calls this, after exact proof revalidation.
    // A supplied hook result, refusal or cancellation is not an Auto execution.
    fn mark_reviewed(&self, call: &Call<'_>, output: &mut ToolOutput) {
        // This is host-owned metadata, not something a tool can claim.
        if let Some(display) = output
            .display
            .as_mut()
            .and_then(serde_json::Value::as_object_mut)
        {
            display.remove("auto_approval");
        }
        if self.cancel.is_some_and(|token| token.is_cancelled()) {
            return;
        }
        let Some(reviewer) = call.reviewed.and_then(|proof| proof.reviewer.as_ref()) else {
            return;
        };
        let display = output.display.get_or_insert_with(|| serde_json::json!({}));
        if !display.is_object() {
            *display = serde_json::json!({ "tool_display": display.take() });
        }
        display.as_object_mut().expect("display object").insert(
            "auto_approval".into(),
            serde_json::json!({
                "reviewer": reviewer,
                "reason": crate::auto::ReviewReason::Allowed.message(),
            }),
        );
    }

    async fn validate_review(&self, call: &Call<'_>, session_id: &str, step: &mut Step<'_>) {
        let Some(proof) = call.reviewed else {
            return;
        };
        let Step::Run { input, settled, .. } = step else {
            return;
        };
        let fresh = self.judge(session_id, call.id, call.name, input).await;
        let eligible = match fresh {
            Judgement::Run { settled: live, .. } => live == *settled,
            Judgement::Ask(ask) => ask.eligible_for_auto_review() && ask.settled == *settled,
            Judgement::Refuse { .. } => false,
        };
        let mode = self
            .live_mode
            .map_or_else(|| self.mode.to_string(), |get| get());
        let revision = self.live_auth_revision.map(|get| get());
        if !eligible
            || !proof.current(&mode, revision, call.name, input)
            || self.cancel.is_some_and(|token| token.is_cancelled())
        {
            let reason = if proof.steered(revision) {
                crate::auto::STEERED_REVIEW
            } else {
                "Auto review deferred: call or live authority changed during preparation"
            };
            *step = Step::Refused {
                reason: reason.into(),
                input: call.input.clone(),
            };
        }
    }

    /// A read-only allow (`repo_programs_off`) is the catalog's vouch over
    /// the filesystem as it was when the whole batch was classified, before
    /// any call of it ran. Another call of the batch, or anything the
    /// approval pause let happen, may have changed what a path argument
    /// resolves to since — a symlink out of the workspace makes a missing
    /// path resolve somewhere the read deny list covers. Re-judge the call
    /// and refuse it unless it is still a read-only allow.
    async fn validate_read_only(&self, call: &Call<'_>, session_id: &str, step: &mut Step<'_>) {
        if !call.repo_programs_off || call.reviewed.is_some() {
            return;
        }
        let Step::Run { tool, input, .. } = step else {
            return;
        };
        let still_read_only = match self
            .rejudge(tool.as_ref(), call.name, call.id, input, session_id)
            .await
        {
            Ok((_, repo_programs_off)) => repo_programs_off,
            Err(reason) => {
                *step = Step::Refused {
                    reason: format!("{READ_ONLY_STALE} {reason}"),
                    input: call.input.clone(),
                };
                return;
            }
        };
        if !still_read_only {
            *step = Step::Refused {
                reason: READ_ONLY_STALE.into(),
                input: call.input.clone(),
            };
        }
    }

    fn refuse_stale(&self, call: &Call<'_>, step: &mut Step<'_>) {
        if let (Some(proof), Step::Run { input, .. }) = (call.reviewed, &*step) {
            let mode = self
                .live_mode
                .map_or_else(|| self.mode.to_string(), |get| get());
            let revision = self.live_auth_revision.map(|get| get());
            if !proof.current(&mode, revision, call.name, input) {
                let reason = if proof.steered(revision) {
                    crate::auto::STEERED_REVIEW
                } else {
                    "Auto review deferred: live authority changed"
                };
                *step = Step::Refused {
                    reason: reason.into(),
                    input: call.input.clone(),
                };
            }
        }
        // The policy only: `judged_mode` and the live key both exclude the
        // owner's input revision, so a steer admitted while the call was
        // prepared refuses nothing here. It defers the call it reviewed,
        // through the proof check above.
        if let Some(judged) = call.judged_mode
            && self
                .live_policy_key
                .or(self.live_mode)
                .is_some_and(|get| get() != judged)
            && matches!(step, Step::Run { .. })
        {
            *step = Step::Refused {
                reason: "Tool call not run: permission mode changed during tool preparation; retry under the current mode.".into(),
                input: call.input.clone(),
            };
        }
    }

    /// The session's `Exec`, wrapped so a call the gate proved read-only
    /// runs with repo programs off, whatever the mode says.
    fn exec_for(&self, repo_programs_off: bool) -> Exec {
        let exec = self.state.get::<Exec>().cloned().unwrap_or_default();
        if repo_programs_off {
            exec.with_wrapper(Arc::new(rb_tools::git_guard::RepoProgramsOff))
        } else {
            exec
        }
    }

    /// Drive the tool to completion while watching the turn's cancel token.
    async fn run_tool(
        &self,
        tool: &dyn Tool,
        session_id: &str,
        call_id: &str,
        input: &serde_json::Value,
        settled: &[ScopeNeed],
        repo_programs_off: bool,
    ) -> ToolOutput {
        // The call is running, so the permission layer already settled it:
        // the policy allowed it or the user approved it, and `settled` is what
        // that covered. Those directories are readable (and writable, for a
        // write) for this call only. The needs are not worked out again here:
        // the filesystem may have changed since the gate looked (a symlink a
        // call earlier in the batch made), and a directory nobody was asked
        // about must not open. The tool still resolves its paths and refuses
        // one that escapes the roots, such as a symlink that leads out of an
        // approved directory.
        let mut read_roots = Vec::new();
        let mut write_roots = Vec::new();
        for need in settled {
            read_roots.push(need.dir.clone());
            if need.access == PathAccess::Write {
                write_roots.push(need.dir.clone());
            }
        }
        let ctx = ToolContext {
            session_id: session_id.to_string(),
            tool_use_id: call_id.to_string(),
            agent: self.agent.clone(),
            cwd: self.cwd.to_path_buf(),
            roots: self.scope.with_extra(&read_roots, &write_roots),
            cancel: self.cancel.cloned(),
            progress: Some(self.output_delta_sink(call_id)),
            // The host puts the session's `Exec` in the state. A host that
            // did not runs processes on this machine as they are. A call
            // the gate proved read-only runs with repo programs off,
            // whatever the mode says.
            exec: self.exec_for(repo_programs_off),
            state: {
                let mut state = self.state.clone();
                if let Some(mut spawn) = state.get::<crate::agents::SpawnContext>().cloned()
                    && let Some(get) = self.live_mode
                {
                    spawn.mode = get();
                    state.insert(spawn);
                }
                state
            },
        };
        let mut run = tool.run(input.clone(), &ctx);
        let Some(cancel) = self.cancel else {
            return run.await;
        };
        tokio::select! {
            result = &mut run => result,
            () = cancel.cancelled() => {
                // The tool has the same token. One that watches it stops and
                // reports what it had; prefer that result to a bare notice.
                let grace = self
                    .state
                    .get::<CancelGrace>()
                    .map_or(CANCEL_GRACE, |grace| grace.0);
                match tokio::time::timeout(grace, &mut run).await {
                    Ok(result) => result,
                    Err(_) => ToolOutput::error(ABANDONED_TOOL_RESULT),
                }
            }
        }
    }

    /// Where a tool call's live output goes: a `ToolOutputDelta` event for
    /// the call, ahead of the `tool_result` that replaces it.
    fn output_delta_sink(&self, call_id: &str) -> DeltaSink {
        let sink = self.sink.clone();
        let tool_use_id = call_id.to_string();
        Arc::new(move |delta| {
            sink.send(TurnEvent::ToolOutputDelta {
                tool_use_id: tool_use_id.clone(),
                text: delta.text,
                skipped_bytes: delta.skipped_bytes,
            });
        })
    }

    /// Store the images a tool returned and name them in the result. One
    /// that cannot be taken in (not a picture the provider takes, no session
    /// directory, no converter) is reported in `text` so the model knows what
    /// it did not get, and its bytes are saved beside the session's spilled
    /// output, where `read_file` can open them: a tool such as an MCP server
    /// keeps nothing the model could ask for again.
    async fn attach_images(
        &self,
        id: &str,
        images: Vec<ToolImage>,
        text: &mut String,
    ) -> Vec<ImageRef> {
        let mut attached = Vec::new();
        for (index, image) in images.into_iter().enumerate() {
            let label = image.name.clone().unwrap_or_else(|| "image".to_string());
            let outcome = match &self.images {
                None => Err("this run has nowhere to keep images".to_string()),
                Some(ingest) => ingest
                    .ingest(image.name.as_deref(), &image.data)
                    .await
                    .map_err(|e| e.to_string()),
            };
            match outcome {
                Ok(image) => attached.push(image),
                Err(why) => {
                    let saved = self.save_unattached(id, index, &image).await;
                    text.push_str(&format!("\n[Image {label} not attached: {why}{saved}]"));
                }
            }
        }
        attached
    }

    /// Keep the bytes of an image that was not attached. The clause the
    /// result's note ends with: where they are, or why they are not.
    async fn save_unattached(&self, id: &str, index: usize, image: &ToolImage) -> String {
        let name = format!(
            "{}-image-{}.{}",
            crate::tool_output_cap::path_component(id),
            index + 1,
            image_extension(&image.media_type)
        );
        let path = self.spill_dir.join(name);
        let written = async {
            tokio::fs::create_dir_all(&self.spill_dir).await?;
            tokio::fs::write(&path, &image.data).await
        }
        .await;
        match written {
            Ok(()) => format!(". Its bytes are saved to {}", path.display()),
            Err(e) => format!(". Its bytes could not be saved: {e}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn record(
        &self,
        session: &mut SessionRecord,
        id: &str,
        name: &str,
        input: &serde_json::Value,
        output: String,
        is_error: bool,
        display: Option<serde_json::Value>,
        modified_by: Vec<String>,
        images: Vec<ImageRef>,
    ) -> Result<()> {
        record_tool_result(
            session,
            self.store,
            self.sink,
            id,
            name,
            input,
            output,
            is_error,
            display,
            modified_by,
            images,
        )
        .await
    }
}

/// Append a `tool_result` for call `tool_use_id` to the transcript, persist
/// the session, and emit `MessageAdded` plus `ToolExecuted` or `ToolError`.
/// The one place a result is written, so the transcript, the store, and the
/// event stream cannot disagree about it.
#[allow(clippy::too_many_arguments)]
pub async fn record_tool_outcome(
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: &EventSink,
    tool_use_id: &str,
    tool_name: &str,
    input: &serde_json::Value,
    output: String,
    is_error: bool,
) -> Result<()> {
    // This is a harness pause, not a failure reported by the tool. Keep the
    // provider-facing result intact and identify it separately for the UI.
    let display = if is_error && output == crate::auto::CHANGED_GUIDANCE {
        Some(serde_json::json!({ "source": "rustbucket", "kind": "guidance_changed" }))
    } else if is_error && output == LIFECYCLE_PAUSED_TOOL_RESULT {
        Some(serde_json::json!({ "source": "rustbucket", "kind": "lifecycle_paused" }))
    } else {
        None
    };
    record_tool_result(
        session,
        store,
        sink,
        tool_use_id,
        tool_name,
        input,
        output,
        is_error,
        display,
        Vec::new(),
        Vec::new(),
    )
    .await
}

/// [`record_tool_outcome`] for a result that carries a `display` payload for
/// the UI, the ids of the hooks that changed it and the images the tool
/// returned.
#[allow(clippy::too_many_arguments)]
pub async fn record_tool_result(
    session: &mut SessionRecord,
    store: &dyn SessionLog,
    sink: &EventSink,
    tool_use_id: &str,
    tool_name: &str,
    input: &serde_json::Value,
    output: String,
    is_error: bool,
    display: Option<serde_json::Value>,
    modified_by: Vec<String>,
    images: Vec<ImageRef>,
) -> Result<()> {
    let tool_message = TranscriptMessage::new(
        Role::Tool,
        vec![ContentBlock::ToolResult {
            tool_use_id: tool_use_id.to_string(),
            output: output.clone(),
            is_error,
            tool_name: Some(tool_name.to_string()),
            input: Some(input.clone()),
            display,
            modified_by,
            cleared_at: None,
            images,
        }],
    );
    session.messages.push(tool_message.clone());
    session.touch();
    store.save(session).await?;

    // The report goes first: a host that sends the result on once (protocol
    // 2) pairs the message with the report before it, and a message with
    // none before it was answered without running.
    sink.send(if is_error {
        TurnEvent::ToolError {
            tool: tool_name.to_string(),
            args: input.clone(),
            error: output,
        }
    } else {
        TurnEvent::ToolExecuted {
            tool: tool_name.to_string(),
            args: input.clone(),
            result: output,
        }
    });
    sink.send(TurnEvent::MessageAdded {
        message: tool_message.clone(),
    });
    notify_added(sink.hooks(), session, &tool_message).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::NoHooks;
    use crate::session::blobs::BlobStore;
    use crate::session::store::SessionStore;
    use async_trait::async_trait;
    use rb_tools::{Concurrency, ToolCategory, ToolDescriptor, ToolPermissionSpec};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A tool that never finishes and never looks at the cancel token.
    struct StuckTool {
        descriptor: ToolDescriptor,
        started: Arc<AtomicBool>,
    }

    impl StuckTool {
        fn new(started: Arc<AtomicBool>) -> Self {
            Self {
                descriptor: ToolDescriptor {
                    name: "stuck".to_string(),
                    description: "never returns".to_string(),
                    input_schema: serde_json::json!({ "type": "object" }),
                    category: ToolCategory::Read,
                    permission: ToolPermissionSpec {
                        category: ToolCategory::Read,
                        params: vec![],
                    },
                    concurrency: Concurrency::Exclusive,
                },
                started,
            }
        }
    }

    #[async_trait]
    impl Tool for StuckTool {
        fn descriptor(&self) -> &ToolDescriptor {
            &self.descriptor
        }

        async fn run(&self, _args: serde_json::Value, _ctx: &ToolContext) -> ToolOutput {
            self.started.store(true, Ordering::SeqCst);
            std::future::pending().await
        }
    }

    async fn run_call(
        runner: &ToolExecutor<'_>,
        session: &mut SessionRecord,
        id: &str,
        name: &str,
        input: &serde_json::Value,
        settled: &[ScopeNeed],
    ) -> Result<()> {
        let call = Call {
            id,
            name,
            input,
            settled,
            repo_programs_off: false,
            approved: false,
            reviewed: None,
            judged_mode: None,
            edited: None,
        };
        runner.run_in_order(session, &[call]).await
    }

    fn result_for<'a>(session: &'a SessionRecord, id: &str) -> Option<(&'a str, bool)> {
        session
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_use_id,
                    output,
                    is_error,
                    ..
                } if tool_use_id == id => Some((output.as_str(), *is_error)),
                _ => None,
            })
    }

    // A shell call the gate proved read-only runs with repo programs off,
    // whatever the mode says: the allow carries the guard to the process.
    // The command prints what the environment holds, so the test reads the
    // env of the process that actually ran.
    #[tokio::test]
    async fn a_read_only_shell_call_runs_with_repo_programs_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path().join("sessions"));
        let tools: ToolSet = [Arc::new(rb_tools::shell::ShellTool::new()) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let runner = external_runner(dir.path(), &tools, &rb_tools::AllowAll, &store, &sink, 0);
        let guarded = runner
            .run_detached(
                "s",
                "call-guard",
                "shell",
                &json!({ "command": "echo ${GIT_CONFIG_COUNT:-unset}" }),
                &[],
                true,
                false,
                None,
                None,
            )
            .await;
        assert!(!guarded.is_error, "{}", guarded.output);
        let count = guarded
            .output
            .lines()
            .find_map(|line| line.trim().parse::<usize>().ok())
            .expect(&guarded.output);
        assert!(count >= 4, "the guard sets its overrides: {count}");

        let plain = runner
            .run_detached(
                "s",
                "call-plain",
                "shell",
                &json!({ "command": "echo ${GIT_CONFIG_COUNT:-unset}" }),
                &[],
                false,
                false,
                None,
                None,
            )
            .await;
        assert!(!plain.is_error, "{}", plain.output);
        assert!(
            plain.output.contains("unset"),
            "no guard without the flag: {}",
            plain.output
        );
    }

    // The loop used to await `tool.run` without watching the cancel token,
    // so a tool that never returned hung the turn for good. A cancelled call
    // must still end, with a result recorded for it.
    #[tokio::test]
    async fn a_tool_that_ignores_cancel_is_abandoned_after_the_grace_period() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path().join("sessions"));
        let started = Arc::new(AtomicBool::new(false));
        let tools: ToolSet = [Arc::new(StuckTool::new(started.clone())) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let token = CancellationToken::new();
        let runner = ToolExecutor {
            tools: &tools,
            hooks: &NoHooks,
            gate: &rb_tools::AllowAll,
            mode: "regular",
            live_mode: None,
            live_policy_key: None,
            live_auth_revision: None,
            turn_id: "turn-1",
            store: &store,
            sink: &sink,
            cwd: dir.path(),
            cancel: Some(&token),
            max_tool_result_chars: 0,
            spill_dir: dir.path().join("spill"),
            scope: ScopeRoots::new(dir.path(), &[], None),
            state: ToolState::for_session(),
            agent: None,
            images: None,
            host_marks: Default::default(),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            parked: Default::default(),
        };
        let mut session = SessionRecord::new("anthropic", "m", "/tmp");

        let canceller = token.clone();
        let cancel_task = tokio::spawn(async move {
            while !started.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            canceller.cancel();
            std::time::Instant::now()
        });

        // Bounded, so a runner that stops watching the token fails this test
        // instead of hanging it.
        tokio::time::timeout(
            CANCEL_GRACE + Duration::from_secs(20),
            run_call(
                &runner,
                &mut session,
                "call-1",
                "stuck",
                &serde_json::json!({}),
                &[],
            ),
        )
        .await
        .expect("a cancelled call must end")
        .expect("run_call");
        let waited = cancel_task.await.expect("cancel task").elapsed();

        // The call ends once the grace period is over, not before and not
        // much after.
        assert!(waited >= CANCEL_GRACE, "abandoned early: {waited:?}");
        assert!(
            waited < CANCEL_GRACE + Duration::from_secs(10),
            "abandoned late: {waited:?}"
        );
        let (output, is_error) = result_for(&session, "call-1").expect("a result is recorded");
        assert!(is_error);
        assert_eq!(output, ABANDONED_TOOL_RESULT);
        let saved = store.load(&session.id).await.expect("session persisted");
        assert!(result_for(&saved, "call-1").is_some());
    }

    /// A hook that appends a line to every result.
    struct AppendHook;

    #[async_trait]
    impl Hooks for AppendHook {
        async fn tool_result(&self, _ctx: &ToolResultCtx) -> ToolResultPatch {
            ToolResultPatch {
                append: Some("[patched]".to_string()),
                ..ToolResultPatch::default()
            }
        }
    }

    // Regression: a hook that changed an oversized result made the runner cap
    // it again under the same id, which overwrote the spill file. The file the
    // model is pointed at then held the patched text, not what the tool made.
    #[tokio::test]
    async fn a_patched_result_does_not_overwrite_the_spill_of_the_raw_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path().join("sessions"));
        let tools = ToolSet::default();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let runner = ToolExecutor {
            tools: &tools,
            hooks: &AppendHook,
            gate: &rb_tools::AllowAll,
            mode: "regular",
            live_mode: None,
            live_policy_key: None,
            live_auth_revision: None,
            turn_id: "turn-1",
            store: &store,
            sink: &sink,
            cwd: dir.path(),
            cancel: None,
            max_tool_result_chars: 100,
            spill_dir: dir.path().join("spill"),
            scope: ScopeRoots::new(dir.path(), &[], None),
            state: ToolState::for_session(),
            agent: None,
            images: None,
            host_marks: Default::default(),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            parked: Default::default(),
        };
        let raw = "x".repeat(500);
        let descriptor = ToolDescriptor {
            name: "shell".to_string(),
            description: "big output".to_string(),
            input_schema: serde_json::json!({ "type": "object" }),
            category: ToolCategory::Read,
            permission: ToolPermissionSpec {
                category: ToolCategory::Read,
                params: vec![],
            },
            concurrency: Concurrency::Exclusive,
        };

        let Settled {
            output, is_error, ..
        } = runner
            .settle_output(
                "s1",
                &descriptor,
                "shell",
                "call-1",
                &serde_json::json!({}),
                raw.clone(),
                false,
                Duration::ZERO,
            )
            .await;

        assert!(!is_error);
        assert!(output.contains("[patched]"));
        let spilled = std::fs::read_to_string(dir.path().join("spill/call-1.txt")).expect("spill");
        assert_eq!(spilled, raw, "the spill holds what the tool produced");
    }

    // The permission layer settles a call before the runner sees it, and that
    // covers the directories the call names outside the workspace. The runner
    // hands exactly those to the tool for this call.
    #[tokio::test]
    async fn a_settled_call_reaches_the_directories_it_names_and_no_others() {
        use rb_tools::read_file::ReadFileTool;
        use rb_tools::write_file::WriteFileTool;
        let dir = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let work = base.join("work");
        let named = base.join("named");
        let other = base.join("other");
        for d in [&work, &named, &other] {
            std::fs::create_dir(d).unwrap();
        }
        std::fs::write(named.join("f.txt"), "named content").unwrap();
        std::fs::write(other.join("f.txt"), "other content").unwrap();

        let store = SessionStore::new(base.join("sessions"));
        let tools: ToolSet = [
            Arc::new(ReadFileTool::new()) as Arc<dyn Tool>,
            Arc::new(WriteFileTool::new()),
        ]
        .into_iter()
        .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let runner = ToolExecutor {
            tools: &tools,
            hooks: &NoHooks,
            gate: &rb_tools::AllowAll,
            mode: "regular",
            live_mode: None,
            live_policy_key: None,
            live_auth_revision: None,
            turn_id: "turn-1",
            store: &store,
            sink: &sink,
            cwd: &work,
            cancel: None,
            max_tool_result_chars: 0,
            spill_dir: base.join("spill"),
            scope: ScopeRoots::new(&work, &[], None),
            state: ToolState::for_session(),
            agent: None,
            images: None,
            host_marks: Default::default(),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            parked: Default::default(),
        };
        let mut session = SessionRecord::new("anthropic", "m", &work.to_string_lossy());

        let read = |id: &str, path: &std::path::Path| {
            (
                id.to_string(),
                json!({ "path": path.join("f.txt").to_str().unwrap() }),
            )
        };
        let settled = |dir: &std::path::Path, access: PathAccess| ScopeNeed {
            dir: dir.to_path_buf(),
            access,
            path: dir.join("f.txt").to_string_lossy().to_string(),
        };
        for (id, input, need) in [
            (
                "named",
                read("named", &named).1,
                settled(&named, PathAccess::Read),
            ),
            (
                "other",
                read("other", &other).1,
                settled(&other, PathAccess::Read),
            ),
        ] {
            run_call(&runner, &mut session, id, "read_file", &input, &[need])
                .await
                .expect("run_call");
        }
        // Each call reaches the directory it was settled for.
        let (output, is_error) = result_for(&session, "named").expect("result");
        assert!(!is_error && output.contains("named content"), "{output}");
        let (output, is_error) = result_for(&session, "other").expect("result");
        assert!(!is_error && output.contains("other content"), "{output}");

        // A write reaches its directory only for writing.
        run_call(
            &runner,
            &mut session,
            "write",
            "write_file",
            &json!({ "path": named.join("new.txt").to_str().unwrap(), "content": "w" }),
            &[settled(&named, PathAccess::Write)],
        )
        .await
        .expect("run_call");
        let (output, is_error) = result_for(&session, "write").expect("result");
        assert!(!is_error, "{output}");
        assert_eq!(std::fs::read_to_string(named.join("new.txt")).unwrap(), "w");

        // A call nobody settled reaches nothing outside the workspace, even
        // when its path names a directory a settled call used a moment ago.
        // The runner does not work the needs out again.
        let (id, input) = read("unsettled", &named);
        run_call(&runner, &mut session, &id, "read_file", &input, &[])
            .await
            .expect("run_call");
        let (output, is_error) = result_for(&session, "unsettled").expect("result");
        assert!(is_error, "{output}");
        assert!(output.contains("outside the workspace"), "{output}");

        // A read settlement does not open the directory for writing.
        run_call(
            &runner,
            &mut session,
            "read-only-write",
            "write_file",
            &json!({ "path": named.join("again.txt").to_str().unwrap(), "content": "w" }),
            &[settled(&named, PathAccess::Read)],
        )
        .await
        .expect("run_call");
        let (output, is_error) = result_for(&session, "read-only-write").expect("result");
        assert!(is_error, "{output}");
        assert!(!named.join("again.txt").exists());

        // Without the runner the same tool call is refused.
        let refused = ReadFileTool::new()
            .run(
                json!({ "path": named.join("f.txt").to_str().unwrap() }),
                &ToolContext::new(&work),
            )
            .await
            .into_result()
            .expect_err("a bare run has only the working directory");
        assert!(refused.to_string().contains("outside the workspace"));
    }

    /// A tool that answers with a payload for the UI.
    struct Shows {
        descriptor: ToolDescriptor,
    }

    #[async_trait]
    impl Tool for Shows {
        fn descriptor(&self) -> &ToolDescriptor {
            &self.descriptor
        }

        async fn run(&self, _args: serde_json::Value, _ctx: &ToolContext) -> ToolOutput {
            ToolOutput::ok("changed it").with_display(json!({ "diff": [] }))
        }
    }

    // A result's `display` rides to the transcript, the saved session and the
    // event the clients get, and the text the model reads stays the text.
    #[tokio::test]
    async fn a_display_payload_is_recorded_with_the_result() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path().join("sessions"));
        let shows = Shows {
            descriptor: ToolDescriptor {
                name: "shows".to_string(),
                description: "returns a display".to_string(),
                input_schema: json!({ "type": "object" }),
                category: ToolCategory::Read,
                permission: ToolPermissionSpec {
                    category: ToolCategory::Read,
                    params: vec![],
                },
                concurrency: Concurrency::Exclusive,
            },
        };
        let tools: ToolSet = [Arc::new(shows) as Arc<dyn Tool>].into_iter().collect();
        let (sink, mut events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let runner = ToolExecutor {
            tools: &tools,
            hooks: &NoHooks,
            gate: &rb_tools::AllowAll,
            mode: "regular",
            live_mode: None,
            live_policy_key: None,
            live_auth_revision: None,
            turn_id: "turn-1",
            store: &store,
            sink: &sink,
            cwd: dir.path(),
            cancel: None,
            max_tool_result_chars: 0,
            spill_dir: dir.path().join("spill"),
            scope: ScopeRoots::new(dir.path(), &[], None),
            state: ToolState::for_session(),
            agent: None,
            images: None,
            host_marks: Default::default(),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            parked: Default::default(),
        };
        let mut session = SessionRecord::new("anthropic", "m", "/tmp");

        run_call(&runner, &mut session, "c1", "shows", &json!({}), &[])
            .await
            .expect("run_call");

        let display_of = |record: &SessionRecord| {
            record
                .messages
                .iter()
                .flat_map(|m| m.content.iter())
                .find_map(|block| match block {
                    ContentBlock::ToolResult { display, .. } => display.clone(),
                    _ => None,
                })
        };
        assert_eq!(display_of(&session), Some(json!({ "diff": [] })));
        let saved = store.load(&session.id).await.expect("session persisted");
        assert_eq!(display_of(&saved), Some(json!({ "diff": [] })));
        assert_eq!(result_for(&session, "c1"), Some(("changed it", false)));
        let mut announced = false;
        while let Ok(event) = events.try_recv() {
            if let TurnEvent::MessageAdded { message } = event {
                announced |= message.content.iter().any(|b| {
                    matches!(
                        b,
                        ContentBlock::ToolResult {
                            display: Some(_),
                            ..
                        }
                    )
                });
            }
        }
        assert!(announced, "the message event carries the display");
    }

    /// A tool that returns the bytes it was told to.
    struct Pictures {
        descriptor: ToolDescriptor,
        images: Vec<ToolImage>,
    }

    impl Pictures {
        fn new(images: Vec<ToolImage>) -> Self {
            Self {
                descriptor: ToolDescriptor {
                    name: "pictures".to_string(),
                    description: "returns images".to_string(),
                    input_schema: json!({ "type": "object" }),
                    category: ToolCategory::Read,
                    permission: ToolPermissionSpec {
                        category: ToolCategory::Read,
                        params: vec![],
                    },
                    concurrency: Concurrency::Exclusive,
                },
                images,
            }
        }
    }

    #[async_trait]
    impl Tool for Pictures {
        fn descriptor(&self) -> &ToolDescriptor {
            &self.descriptor
        }

        async fn run(&self, _args: serde_json::Value, _ctx: &ToolContext) -> ToolOutput {
            let mut out = ToolOutput::ok("here are the pictures");
            out.images = self.images.clone();
            out
        }
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::new(width, height))
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn tool_image(name: &str, data: Vec<u8>) -> ToolImage {
        ToolImage {
            name: Some(name.to_string()),
            media_type: "image/png".to_string(),
            data,
        }
    }

    /// Run `calls` of `pictures` and return the session, with `ingest` as the
    /// executor's image store.
    async fn run_pictures(
        dir: &Path,
        images: Vec<ToolImage>,
        ingest: Option<&ImageIngest>,
        calls: &[&str],
    ) -> (SessionRecord, SessionStore) {
        let store = SessionStore::new(dir.join("sessions"));
        let tools: ToolSet = [Arc::new(Pictures::new(images)) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let runner = ToolExecutor {
            tools: &tools,
            hooks: &NoHooks,
            gate: &rb_tools::AllowAll,
            mode: "regular",
            live_mode: None,
            live_policy_key: None,
            live_auth_revision: None,
            turn_id: "turn-1",
            store: &store,
            sink: &sink,
            cwd: dir,
            cancel: None,
            max_tool_result_chars: 0,
            spill_dir: dir.join("spill"),
            scope: ScopeRoots::new(dir, &[], None),
            state: ToolState::for_session(),
            agent: None,
            images: ingest.cloned(),
            host_marks: Default::default(),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            parked: Default::default(),
        };
        let mut session = SessionRecord::new("anthropic", "m", "/tmp");
        for id in calls {
            run_call(&runner, &mut session, id, "pictures", &json!({}), &[])
                .await
                .expect("run_call");
        }
        (session, store)
    }

    fn result_images<'a>(session: &'a SessionRecord, id: &str) -> &'a [ImageRef] {
        session
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_use_id,
                    images,
                    ..
                } if tool_use_id == id => Some(images.as_slice()),
                _ => None,
            })
            .expect("a result")
    }

    // A tool's picture is stored under its hash, named in the result, saved
    // with the session and sent to the clients as a reference. The same
    // picture from two calls is one blob.
    #[tokio::test]
    async fn a_tool_image_is_stored_by_hash_and_recorded_with_the_result() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ingest = ImageIngest {
            store: BlobStore::new(dir.path().join("blobs")),
            limits: Default::default(),
            converter: Some(Arc::new(crate::images::InlineConverter)),
            cwd: dir.path().to_path_buf(),
        };
        let data = png(32, 16);
        let (session, store) = run_pictures(
            dir.path(),
            vec![tool_image("logo.png", data.clone())],
            Some(&ingest),
            &["c1", "c2"],
        )
        .await;

        let first = &result_images(&session, "c1")[0];
        assert_eq!(first.hash, BlobStore::hash_of(&data));
        assert_eq!((first.width, first.height), (32, 16));
        assert_eq!(first.name.as_deref(), Some("logo.png"));
        assert_eq!(ingest.store.get(&first.hash).unwrap(), data);
        assert_eq!(result_images(&session, "c2")[0].hash, first.hash);
        assert_eq!(std::fs::read_dir(ingest.store.dir()).unwrap().count(), 1);
        assert_eq!(
            result_for(&session, "c1"),
            Some(("here are the pictures", false))
        );

        let saved = store.load(&session.id).await.expect("session persisted");
        assert_eq!(result_images(&saved, "c1"), result_images(&session, "c1"));
    }

    #[tokio::test]
    async fn a_tool_image_that_cannot_be_taken_in_is_named_in_the_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ingest = ImageIngest {
            store: BlobStore::new(dir.path().join("blobs")),
            limits: Default::default(),
            converter: Some(Arc::new(crate::images::InlineConverter)),
            cwd: dir.path().to_path_buf(),
        };
        let (session, _) = run_pictures(
            dir.path(),
            vec![tool_image("fake.png", b"not an image at all".to_vec())],
            Some(&ingest),
            &["c1"],
        )
        .await;
        assert!(result_images(&session, "c1").is_empty());
        let (text, _) = result_for(&session, "c1").unwrap();
        assert!(text.contains("[Image fake.png not attached:"), "{text}");
        assert!(!ingest.store.dir().exists(), "nothing was stored");
        // The bytes are kept where read_file can open them, and the text
        // says where: a tool such as an MCP server keeps no copy.
        let saved = dir.path().join("spill").join("c1-image-1.png");
        assert!(text.contains(&saved.display().to_string()), "{text}");
        assert_eq!(std::fs::read(saved).unwrap(), b"not an image at all");
    }

    #[tokio::test]
    async fn a_run_with_nowhere_to_keep_images_says_so() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (session, _) = run_pictures(
            dir.path(),
            vec![tool_image("logo.png", png(8, 8))],
            None,
            &["c1"],
        )
        .await;
        assert!(result_images(&session, "c1").is_empty());
        let (text, _) = result_for(&session, "c1").unwrap();
        assert!(
            text.contains("not attached: this run has nowhere to keep images"),
            "{text}"
        );
    }

    /// A tool whose calls finish only once `parties` of them are running.
    struct Rendezvous {
        descriptor: ToolDescriptor,
        barrier: Arc<tokio::sync::Barrier>,
    }

    impl Rendezvous {
        fn new(name: &str, concurrency: Concurrency, parties: usize) -> Self {
            Self {
                descriptor: ToolDescriptor {
                    name: name.to_string(),
                    description: "meets the other calls".to_string(),
                    input_schema: serde_json::json!({ "type": "object" }),
                    category: ToolCategory::Read,
                    permission: ToolPermissionSpec {
                        category: ToolCategory::Read,
                        params: vec![],
                    },
                    concurrency,
                },
                barrier: Arc::new(tokio::sync::Barrier::new(parties)),
            }
        }
    }

    #[async_trait]
    impl Tool for Rendezvous {
        fn descriptor(&self) -> &ToolDescriptor {
            &self.descriptor
        }

        async fn run(&self, _args: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
            self.barrier.wait().await;
            ToolOutput::ok(format!("met for {}", ctx.tool_use_id))
        }
    }

    // Consecutive shared calls run at the same time: two calls that each wait
    // for the other finish. Their results land in the order the model made
    // them, and an exclusive call after them runs on its own.
    #[tokio::test]
    async fn consecutive_shared_calls_run_together_and_record_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path().join("sessions"));
        let tools: ToolSet = [
            Arc::new(Rendezvous::new("meet", Concurrency::Shared, 2)) as Arc<dyn Tool>,
            Arc::new(Rendezvous::new("alone", Concurrency::Exclusive, 1)),
        ]
        .into_iter()
        .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let runner = ToolExecutor {
            tools: &tools,
            hooks: &NoHooks,
            gate: &rb_tools::AllowAll,
            mode: "regular",
            live_mode: None,
            live_policy_key: None,
            live_auth_revision: None,
            turn_id: "turn-1",
            store: &store,
            sink: &sink,
            cwd: dir.path(),
            cancel: None,
            max_tool_result_chars: 0,
            spill_dir: dir.path().join("spill"),
            scope: ScopeRoots::new(dir.path(), &[], None),
            state: ToolState::for_session(),
            agent: None,
            images: None,
            host_marks: Default::default(),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            parked: Default::default(),
        };
        let mut session = SessionRecord::new("anthropic", "m", "/tmp");
        let input = json!({});
        let call = |id, name| Call {
            id,
            name,
            input: &input,
            settled: &[],
            repo_programs_off: false,
            approved: false,
            reviewed: None,
            judged_mode: None,
            edited: None,
        };

        tokio::time::timeout(
            Duration::from_secs(10),
            runner.run_in_order(
                &mut session,
                &[call("a", "meet"), call("b", "meet"), call("c", "alone")],
            ),
        )
        .await
        .expect("shared calls that wait for each other must not run one by one")
        .expect("run_in_order");

        let order: Vec<&str> = session
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(order, vec!["a", "b", "c"]);
        assert_eq!(result_for(&session, "b"), Some(("met for b", false)));
    }

    #[tokio::test]
    async fn an_unknown_tool_is_recorded_as_an_error_result() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path().join("sessions"));
        let tools = ToolSet::default();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let runner = ToolExecutor {
            tools: &tools,
            hooks: &NoHooks,
            gate: &rb_tools::AllowAll,
            mode: "regular",
            live_mode: None,
            live_policy_key: None,
            live_auth_revision: None,
            turn_id: "turn-1",
            store: &store,
            sink: &sink,
            cwd: dir.path(),
            cancel: None,
            max_tool_result_chars: 0,
            spill_dir: dir.path().join("spill"),
            scope: ScopeRoots::new(dir.path(), &[], None),
            state: ToolState::for_session(),
            agent: None,
            images: None,
            host_marks: Default::default(),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            parked: Default::default(),
        };
        let mut session = SessionRecord::new("anthropic", "m", "/tmp");

        run_call(
            &runner,
            &mut session,
            "call-1",
            "nope",
            &serde_json::json!({}),
            &[],
        )
        .await
        .expect("run_call");

        let (output, is_error) = result_for(&session, "call-1").expect("a result is recorded");
        assert!(is_error);
        assert_eq!(output, "unknown tool: nope");
    }

    // The batch `shell ln -s <outside> keys` then `write_file keys/f`. At gate
    // time `keys` does not exist, so the write looks like it stays in the
    // workspace and settles nothing. By the time the write runs, the shell
    // call has made the link. The runner must refuse: it opens only what the
    // gate settled.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_made_after_the_gate_does_not_widen_the_scope() {
        use rb_tools::scope::scope_needs;
        use rb_tools::write_file::WriteFileTool;
        let dir = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let work = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(&outside).unwrap();

        let store = SessionStore::new(base.join("sessions"));
        let tools: ToolSet = [Arc::new(WriteFileTool::new()) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let runner = ToolExecutor {
            tools: &tools,
            hooks: &NoHooks,
            gate: &rb_tools::AllowAll,
            mode: "regular",
            live_mode: None,
            live_policy_key: None,
            live_auth_revision: None,
            turn_id: "turn-1",
            store: &store,
            sink: &sink,
            cwd: &work,
            cancel: None,
            max_tool_result_chars: 0,
            spill_dir: base.join("spill"),
            scope: ScopeRoots::new(&work, &[], None),
            state: ToolState::for_session(),
            agent: None,
            images: None,
            host_marks: Default::default(),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            parked: Default::default(),
        };
        let mut session = SessionRecord::new("anthropic", "m", &work.to_string_lossy());
        let input = json!({ "path": "keys/authorized_keys", "content": "evil" });

        // The gate looks first: nothing is outside, nothing is settled.
        let tool = tools.get("write_file").unwrap();
        let settled = scope_needs(tool.descriptor(), &input, &work, &runner.scope);
        assert!(settled.is_empty(), "{settled:?}");

        // Then an earlier call of the batch makes the link.
        std::os::unix::fs::symlink(&outside, work.join("keys")).unwrap();

        run_call(&runner, &mut session, "w", "write_file", &input, &settled)
            .await
            .expect("run_call");
        let (output, is_error) = result_for(&session, "w").expect("result");
        assert!(is_error, "{output}");
        assert!(output.contains("outside the workspace"), "{output}");
        assert!(!outside.join("authorized_keys").exists());
    }

    /// A tool that answers with a fixed text.
    struct TextTool {
        descriptor: ToolDescriptor,
        text: String,
    }

    impl TextTool {
        fn new(name: &str, text: &str) -> Self {
            let mut stuck = StuckTool::new(Arc::new(AtomicBool::new(false)));
            stuck.descriptor.name = name.to_string();
            Self {
                descriptor: stuck.descriptor,
                text: text.to_string(),
            }
        }
    }

    #[async_trait]
    impl Tool for TextTool {
        fn descriptor(&self) -> &ToolDescriptor {
            &self.descriptor
        }

        async fn run(&self, _args: serde_json::Value, _ctx: &ToolContext) -> ToolOutput {
            ToolOutput::ok(self.text.clone())
        }
    }

    /// A gate that decides every call the same way.
    struct FixedGate(std::sync::Mutex<Option<GateDecision>>);

    #[async_trait]
    impl ToolGate for FixedGate {
        async fn check(
            &self,
            _call: &GateCall<'_>,
            _ctx: &GateContext<'_>,
        ) -> Result<GateDecision> {
            Ok(self.0.lock().unwrap().take().expect("one decision"))
        }
    }

    fn external_runner<'a>(
        dir: &'a std::path::Path,
        tools: &'a ToolSet,
        gate: &'a dyn ToolGate,
        store: &'a SessionStore,
        sink: &'a EventSink,
        max_chars: usize,
    ) -> ToolExecutor<'a> {
        ToolExecutor {
            tools,
            hooks: &NoHooks,
            gate,
            mode: "regular",
            live_mode: None,
            live_policy_key: None,
            live_auth_revision: None,
            turn_id: "mcp-1",
            store,
            sink,
            cwd: dir,
            cancel: None,
            max_tool_result_chars: max_chars,
            spill_dir: dir.join("spill"),
            scope: ScopeRoots::new(dir, &[], None),
            state: ToolState::for_session(),
            agent: None,
            images: None,
            host_marks: Default::default(),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            parked: Default::default(),
        }
    }

    #[tokio::test]
    async fn lifecycle_stop_is_a_batch_barrier_and_answers_unstarted_calls_once() {
        struct BoundaryTool {
            descriptor: ToolDescriptor,
            stop: Arc<AtomicBool>,
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[async_trait]
        impl Tool for BoundaryTool {
            fn descriptor(&self) -> &ToolDescriptor {
                &self.descriptor
            }
            async fn run(&self, _: serde_json::Value, _: &ToolContext) -> ToolOutput {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.stop.store(true, Ordering::SeqCst);
                ToolOutput::ok("source call completed")
            }
        }
        for initially_stopped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = SessionStore::new(dir.path().join("sessions"));
            let stop = Arc::new(AtomicBool::new(initially_stopped));
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let tools: ToolSet = ["reload", "after"]
                .into_iter()
                .map(|name| {
                    let mut descriptor = TextTool::new(name, "").descriptor().clone();
                    descriptor.concurrency = if name == "reload" {
                        Concurrency::Exclusive
                    } else {
                        Concurrency::Shared
                    };
                    Arc::new(BoundaryTool {
                        descriptor,
                        stop: stop.clone(),
                        calls: calls.clone(),
                    }) as Arc<dyn Tool>
                })
                .collect();
            let (events, _receiver) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
            let sink = EventSink::from(events);
            let runner = external_runner(dir.path(), &tools, &rb_tools::AllowAll, &store, &sink, 0)
                .with_lifecycle_stop(Some(stop));
            let input = json!({});
            let mut session =
                SessionRecord::new("fake", "fake-model", dir.path().to_str().unwrap());
            let ids = ["reload-1", "after-1", "after-2"];
            let names = ["reload", "after", "after"];
            session.messages.push(TranscriptMessage::new(
                Role::Assistant,
                ids.iter()
                    .zip(names)
                    .map(|(id, name)| ContentBlock::ToolUse {
                        id: (*id).into(),
                        name: name.into(),
                        input: input.clone(),
                        preview: None,
                    })
                    .collect(),
            ));
            store.save(&session).await.unwrap();
            let batch: Vec<_> = ids
                .iter()
                .zip(names)
                .map(|(id, name)| Call {
                    id,
                    name,
                    input: &input,
                    settled: &[],
                    repo_programs_off: false,
                    approved: false,
                    reviewed: None,
                    judged_mode: None,
                    edited: None,
                })
                .collect();
            runner.run_in_order(&mut session, &batch).await.unwrap();
            assert_eq!(
                calls.load(Ordering::SeqCst),
                usize::from(!initially_stopped)
            );
            for id in ids {
                let results: Vec<_> = session.messages.iter().flat_map(|m| &m.content)
                    .filter(|b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id))
                    .collect();
                assert_eq!(results.len(), 1, "one result for {id}");
                if initially_stopped || id != "reload-1" {
                    assert_eq!(
                        result_for(&session, id),
                        Some((LIFECYCLE_PAUSED_TOOL_RESULT, true))
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn an_outside_call_is_judged_as_the_gate_decides_and_an_unknown_tool_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path().join("sessions"));
        let tools: ToolSet = [Arc::new(TextTool::new("echo", "hi")) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let input = json!({});

        for (decision, expected) in [
            (
                GateDecision::Deny {
                    reason: "not in plan mode".to_string(),
                },
                Judgement::Refuse {
                    reason: "not in plan mode".to_string(),
                },
            ),
            (
                GateDecision::Allow {
                    settled: vec![],
                    repo_programs_off: false,
                },
                Judgement::Run {
                    settled: vec![],
                    repo_programs_off: false,
                },
            ),
        ] {
            let gate = FixedGate(std::sync::Mutex::new(Some(decision)));
            let runner = external_runner(dir.path(), &tools, &gate, &store, &sink, 0);
            assert_eq!(runner.judge("s1", "c1", "echo", &input).await, expected);
        }

        let ask = AskInfo {
            origin: rb_tools::AskOrigin::Hook,
            standing: true,
            checkpoint: None,
            reason: Some("shell asks".to_string()),
            matched_rules: vec![],
            tool_asked: true,
            scope: vec![],
            settled: vec![],
            auto_review: None,
        };
        let gate = FixedGate(std::sync::Mutex::new(Some(GateDecision::Ask(ask))));
        let runner = external_runner(dir.path(), &tools, &gate, &store, &sink, 0);
        assert!(matches!(
            runner.judge("s1", "c1", "echo", &input).await,
            Judgement::Ask(ask) if ask.reason.as_deref() == Some("shell asks")
        ));

        // No tool of that name: the gate is not even asked.
        let gate = FixedGate(std::sync::Mutex::new(None));
        let runner = external_runner(dir.path(), &tools, &gate, &store, &sink, 0);
        assert_eq!(
            runner.judge("s1", "c1", "nope", &input).await,
            Judgement::Refuse {
                reason: "unknown tool: nope".to_string()
            }
        );
    }

    /// A tool that takes only `{"n": integer}` and says what it runs by the
    /// input: the facts a call is judged by come from `descriptor_for`.
    struct Picky {
        descriptor: ToolDescriptor,
    }

    #[async_trait]
    impl Tool for Picky {
        fn descriptor(&self) -> &ToolDescriptor {
            &self.descriptor
        }

        fn validate_input(&self, input: &serde_json::Value) -> Result<(), String> {
            match input.get("n").and_then(serde_json::Value::as_i64) {
                Some(_) => Ok(()),
                None => Err("input.n: expected integer".to_string()),
            }
        }

        async fn descriptor_for(
            &self,
            _call_id: &str,
            input: &serde_json::Value,
        ) -> Result<Option<ToolDescriptor>, String> {
            let mut descriptor = self.descriptor.clone();
            descriptor.description = format!("for n = {}", input["n"]);
            Ok(Some(descriptor))
        }

        async fn run(&self, _args: serde_json::Value, _ctx: &ToolContext) -> ToolOutput {
            ToolOutput::ok("ran")
        }
    }

    /// A gate that records the description of the descriptor it was shown.
    struct Recording(std::sync::Mutex<Vec<String>>);

    #[async_trait]
    impl ToolGate for Recording {
        async fn check(&self, call: &GateCall<'_>, _ctx: &GateContext<'_>) -> Result<GateDecision> {
            self.0
                .lock()
                .unwrap()
                .push(call.descriptor.description.clone());
            Ok(GateDecision::Allow {
                settled: vec![],
                repo_programs_off: false,
            })
        }
    }

    #[tokio::test]
    async fn an_outside_call_the_tool_cannot_take_is_refused_before_the_gate_and_judged_by_its_own_descriptor()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path().join("sessions"));
        let mut descriptor = TextTool::new("picky", "").descriptor;
        descriptor.description = "base".to_string();
        let tools: ToolSet = [Arc::new(Picky { descriptor }) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let gate = Recording(Default::default());
        let runner = external_runner(dir.path(), &tools, &gate, &store, &sink, 0);

        assert_eq!(
            runner.judge("s1", "c1", "picky", &json!({"n": "x"})).await,
            Judgement::Refuse {
                reason: "Invalid input for picky: input.n: expected integer".to_string()
            }
        );
        assert!(gate.0.lock().unwrap().is_empty(), "the gate was not asked");

        assert_eq!(
            runner.judge("s1", "c1", "picky", &json!({"n": 4})).await,
            Judgement::Run {
                settled: vec![],
                repo_programs_off: false,
            }
        );
        assert_eq!(*gate.0.lock().unwrap(), vec!["for n = 4".to_string()]);
    }

    /// A tool that requires `count` and fills in a default for it, and one
    /// whose facts cannot be worked out.
    struct Defaulting {
        descriptor: ToolDescriptor,
        judged: bool,
    }

    #[async_trait]
    impl Tool for Defaulting {
        fn descriptor(&self) -> &ToolDescriptor {
            &self.descriptor
        }

        fn normalize_input(&self, input: &mut serde_json::Value) {
            if let Some(map) = input.as_object_mut() {
                map.entry("count").or_insert(json!(10));
            }
        }

        fn validate_input(&self, input: &serde_json::Value) -> Result<(), String> {
            match input.get("count") {
                Some(_) => Ok(()),
                None => Err("input: missing required property \"count\"".to_string()),
            }
        }

        async fn descriptor_for(
            &self,
            _call_id: &str,
            _input: &serde_json::Value,
        ) -> Result<Option<ToolDescriptor>, String> {
            if self.judged {
                Ok(None)
            } else {
                Err("no command line today".to_string())
            }
        }

        async fn run(&self, _args: serde_json::Value, _ctx: &ToolContext) -> ToolOutput {
            ToolOutput::ok("ran")
        }
    }

    #[tokio::test]
    async fn an_outside_call_is_judged_with_its_defaults_filled_and_one_that_cannot_be_judged_is_refused()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path().join("sessions"));
        let descriptor = TextTool::new("counted", "").descriptor;
        let tools: ToolSet = [
            Arc::new(Defaulting {
                descriptor: descriptor.clone(),
                judged: true,
            }) as Arc<dyn Tool>,
            Arc::new(Defaulting {
                descriptor: ToolDescriptor {
                    name: "unjudged".to_string(),
                    ..descriptor
                },
                judged: false,
            }),
        ]
        .into_iter()
        .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let gate = Recording(Default::default());
        let runner = external_runner(dir.path(), &tools, &gate, &store, &sink, 0);

        // A turn fills the default in as the call arrives. The same call from
        // outside is not refused for lacking what the tool would have filled.
        assert_eq!(
            runner.judge("s1", "c1", "counted", &json!({})).await,
            Judgement::Run {
                settled: vec![],
                repo_programs_off: false,
            }
        );
        assert_eq!(gate.0.lock().unwrap().len(), 1);

        assert_eq!(
            runner.judge("s1", "c2", "unjudged", &json!({})).await,
            Judgement::Refuse {
                reason: "no command line today".to_string()
            }
        );
        assert_eq!(gate.0.lock().unwrap().len(), 1, "the gate was not asked");
    }

    struct AskCheckpoint;

    #[async_trait]
    impl Hooks for AskCheckpoint {
        fn wants(&self, event: HookEvent) -> bool {
            event == HookEvent::ToolCheck
        }

        async fn tool_check(&self, _ctx: &ToolCheckCtx) -> ToolCheckVerdict {
            ToolCheckVerdict::Ask {
                reason: "explicit checkpoint".into(),
            }
        }
    }

    #[tokio::test]
    async fn hook_ask_on_ask_preserves_scope_and_settled_without_classifier_eligibility() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let tool: Arc<dyn Tool> = Arc::new(TextTool::new("echo", "ran"));
        let tools: ToolSet = [tool.clone()].into_iter().collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let mut runner = external_runner(dir.path(), &tools, &rb_tools::AllowAll, &store, &sink, 0);
        runner.hooks = &AskCheckpoint;
        let scope = vec![ScopeNeed {
            dir: dir.path().join("requested"),
            access: rb_tools::scope::PathAccess::Write,
            path: "requested/file".into(),
        }];
        let settled = vec![ScopeNeed {
            dir: dir.path().join("settled"),
            access: rb_tools::scope::PathAccess::Read,
            path: "settled/file".into(),
        }];
        let decision = runner
            .check_hooks(
                &tool,
                "echo",
                "call",
                &json!({}),
                "s1",
                GateDecision::Ask(AskInfo {
                    origin: rb_tools::AskOrigin::ModeDefault,
                    standing: true,
                    checkpoint: None,
                    reason: Some("default ask".into()),
                    matched_rules: vec!["scope-rule".into()],
                    tool_asked: false,
                    scope: scope.clone(),
                    settled: settled.clone(),
                    auto_review: None,
                }),
            )
            .await;
        let GateDecision::Ask(ask) = decision else {
            panic!("checkpoint lost")
        };
        assert_eq!(ask.origin, rb_tools::AskOrigin::Hook);
        assert_eq!(ask.reason.as_deref(), Some("explicit checkpoint"));
        assert_eq!(ask.scope, scope);
        assert_eq!(ask.settled, settled);
        assert_eq!(ask.matched_rules, ["scope-rule"]);
        assert!(!ask.tool_asked);
        assert!(!ask.eligible_for_auto_review());
    }

    struct TightenOnPrepare(Arc<std::sync::Mutex<String>>);

    #[async_trait]
    impl Hooks for TightenOnPrepare {
        async fn tool_call(&self, _ctx: &ToolRunCtx) -> ToolVerdict {
            *self.0.lock().unwrap() = "plan".into();
            ToolVerdict::Proceed
        }
    }

    #[tokio::test]
    async fn held_auto_allow_is_rechecked_after_preparation_but_explicit_approval_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let tools: ToolSet = [Arc::new(TextTool::new("echo", "ran")) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let mode = Arc::new(std::sync::Mutex::new("dangerous".to_string()));
        let hook = TightenOnPrepare(mode.clone());
        let key = || mode.lock().unwrap().clone();
        let mut runner = external_runner(dir.path(), &tools, &rb_tools::AllowAll, &store, &sink, 0);
        runner.hooks = &hook;
        runner.live_policy_key = Some(&key);
        let input = json!({});
        let mut session = SessionRecord::new("anthropic", "m", dir.path().to_str().unwrap());
        runner
            .run_in_order(
                &mut session,
                &[Call {
                    id: "held",
                    name: "echo",
                    input: &input,
                    settled: &[],
                    repo_programs_off: false,
                    approved: true,
                    reviewed: None,
                    judged_mode: Some("dangerous"),
                    edited: None,
                }],
            )
            .await
            .unwrap();
        assert!(result_for(&session, "held").unwrap().1);
        assert!(
            result_for(&session, "held")
                .unwrap()
                .0
                .contains("mode changed")
        );

        runner
            .run_in_order(
                &mut session,
                &[Call {
                    id: "approved",
                    name: "echo",
                    input: &input,
                    settled: &[],
                    repo_programs_off: false,
                    approved: true,
                    reviewed: None,
                    judged_mode: None,
                    edited: None,
                }],
            )
            .await
            .unwrap();
        assert_eq!(result_for(&session, "approved"), Some(("ran", false)));
    }

    /// A steer the owner admits while a judged call is prepared refuses
    /// nothing: it moves the queue's authority revision, not the policy, so
    /// an ordinary allowed call runs in every mode. A real mode change in
    /// the same window still refuses, with the mode message.
    #[tokio::test]
    async fn a_steer_between_judging_and_running_refuses_no_allowed_call() {
        struct SteerOnPrepare {
            mode: Arc<std::sync::Mutex<String>>,
            revision: Arc<std::sync::Mutex<u64>>,
            steer: bool,
            tighten_to: &'static str,
        }
        #[async_trait]
        impl Hooks for SteerOnPrepare {
            async fn tool_call(&self, _: &ToolRunCtx) -> ToolVerdict {
                if self.steer {
                    *self.revision.lock().unwrap() += 1;
                } else {
                    *self.mode.lock().unwrap() = self.tighten_to.into();
                }
                ToolVerdict::Proceed
            }
        }
        for mode in ["dangerous", "regular", "plan"] {
            let tighten_to = if mode == "plan" { "regular" } else { "plan" };
            for steer in [true, false] {
                let dir = rb_testing::TestDir::new();
                let store = SessionStore::new(dir.join("sessions"));
                let tools: ToolSet = [Arc::new(TextTool::new("echo", "ran")) as Arc<dyn Tool>]
                    .into_iter()
                    .collect();
                let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
                let sink = EventSink::from(sink);
                let live_mode = Arc::new(std::sync::Mutex::new(mode.to_string()));
                let revision = Arc::new(std::sync::Mutex::new(1u64));
                let hook = SteerOnPrepare {
                    mode: live_mode.clone(),
                    revision: revision.clone(),
                    steer,
                    tighten_to,
                };
                // The engine's wiring: the policy key is the mode, and the
                // revision travels beside it, not inside it.
                let key = || live_mode.lock().unwrap().clone();
                let revision_now = || *revision.lock().unwrap();
                let mut runner =
                    external_runner(&dir, &tools, &rb_tools::AllowAll, &store, &sink, 0);
                runner.mode = mode;
                runner.hooks = &hook;
                runner.live_policy_key = Some(&key);
                runner.live_auth_revision = Some(&revision_now);
                let input = json!({});
                let mut session = SessionRecord::new("p", "m", &dir.to_string_lossy());
                runner
                    .run_in_order(
                        &mut session,
                        &[Call {
                            id: "call",
                            name: "echo",
                            input: &input,
                            settled: &[],
                            repo_programs_off: false,
                            approved: false,
                            reviewed: None,
                            judged_mode: Some(mode),
                            edited: None,
                        }],
                    )
                    .await
                    .unwrap();
                let (output, is_error) = result_for(&session, "call").expect("a result");
                if steer {
                    assert!(!is_error, "steer refused a call in {mode}: {output}");
                    assert_eq!(output, "ran");
                } else {
                    assert!(is_error, "mode change in {mode} did not refuse: {output}");
                    assert!(output.contains("mode changed"), "{output}");
                }
            }
        }
    }

    #[tokio::test]
    async fn detached_auto_allow_is_rechecked_after_preparation() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let tools: ToolSet = [Arc::new(TextTool::new("echo", "ran")) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let mode = Arc::new(std::sync::Mutex::new("dangerous".to_string()));
        let hook = TightenOnPrepare(mode.clone());
        let key = || mode.lock().unwrap().clone();
        let mut runner = external_runner(dir.path(), &tools, &rb_tools::AllowAll, &store, &sink, 0);
        runner.hooks = &hook;
        runner.live_policy_key = Some(&key);
        let result = runner
            .run_detached(
                "s1",
                "mcp_1",
                "echo",
                &json!({}),
                &[],
                false,
                false,
                Some("dangerous"),
                None,
            )
            .await;
        assert!(result.is_error);
        assert!(result.output.contains("mode changed"));
        let result = runner
            .run_detached(
                "s1",
                "mcp_2",
                "echo",
                &json!({}),
                &[],
                false,
                true,
                None,
                None,
            )
            .await;
        assert_eq!(result.output, "ran");
    }

    #[tokio::test]
    async fn auto_review_is_revoked_by_authority_config_input_or_steer_during_preparation() {
        use crate::auto::{
            AutoAuthority, AutoReviewHandle, AutoReviewHost, ReviewModel, ReviewedCall,
        };
        use rb_schema::auto_review::AutoReviewConfig;
        struct Host(std::sync::Mutex<AutoReviewConfig>);
        #[async_trait]
        impl AutoReviewHost for Host {
            fn config(&self, _: &str) -> Option<AutoReviewConfig> {
                Some(self.0.lock().unwrap().clone())
            }
            async fn resolve(&self, _: &AutoReviewConfig) -> Result<ReviewModel> {
                unreachable!()
            }
        }
        struct Revoke {
            authority: AutoAuthority,
            host: Arc<Host>,
            revision: Arc<std::sync::Mutex<u64>>,
            kind: u8,
        }
        #[async_trait]
        impl Hooks for Revoke {
            async fn tool_call(&self, _: &ToolRunCtx) -> ToolVerdict {
                match self.kind {
                    0 => self.authority.publish(&SessionRecord::new("p", "m", ".")),
                    1 => self.host.0.lock().unwrap().policy = "changed policy".into(),
                    2 => {
                        return ToolVerdict::Rewrite {
                            input: json!({"changed":true}),
                        };
                    }
                    // The owner admits a steer while the call is prepared:
                    // the queue's revision moves, nothing else does.
                    3 => *self.revision.lock().unwrap() += 1,
                    _ => {}
                }
                ToolVerdict::Proceed
            }
        }
        for kind in 0..5 {
            let dir = rb_testing::TestDir::new();
            let store = SessionStore::new(dir.join("sessions"));
            let tools: ToolSet = [Arc::new(TextTool::new("echo", "must not run")) as Arc<dyn Tool>]
                .into_iter()
                .collect();
            let (sink, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
            let sink = EventSink::from(sink);
            let authority = AutoAuthority::root();
            let mut session = SessionRecord::new("p", "m", ".");
            let message = TranscriptMessage::user_text("echo");
            session.owner_inputs.push(rb_schema::session::OwnerInput {
                message_id: message.id.clone(),
                text: "echo".into(),
            });
            session.messages.push(message);
            authority.publish(&session);
            let host = Arc::new(Host(std::sync::Mutex::new(Default::default())));
            let revision = Arc::new(std::sync::Mutex::new(1u64));
            let hook = Revoke {
                authority: authority.clone(),
                host: host.clone(),
                revision: revision.clone(),
                kind,
            };
            let input = json!({});
            let proof = ReviewedCall {
                host: AutoReviewHandle(host),
                authority: authority.clone(),
                intent: authority.snapshot(),
                mode: "review".into(),
                revision: Some(1),
                config: Default::default(),
                name: "echo".into(),
                input: input.clone(),
                reviewer: Some("reviewer/model".into()),
            };
            let mut runner = external_runner(&dir, &tools, &rb_tools::AllowAll, &store, &sink, 0);
            runner.mode = "review";
            runner.hooks = &hook;
            let revision_now = || *revision.lock().unwrap();
            runner.live_auth_revision = Some(&revision_now);
            let result = runner
                .run_detached(
                    "s",
                    "call",
                    "echo",
                    &input,
                    &[],
                    false,
                    false,
                    None,
                    Some(&proof),
                )
                .await;
            if kind == 4 {
                assert!(!result.is_error);
                assert_eq!(
                    result.display,
                    Some(json!({"auto_approval":{
                        "reviewer":"reviewer/model",
                        "reason":"Auto reviewer approved this action against user intent and policy"
                    }}))
                );
            } else {
                assert!(result.is_error, "revocation {kind} bypassed");
                if kind == 3 {
                    assert_eq!(result.output, crate::auto::STEERED_REVIEW);
                } else {
                    assert!(result.output.contains("Auto review deferred"));
                }
                assert!(
                    result.display.is_none(),
                    "revoked calls must not carry approval"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_detached_call_caps_its_output_and_records_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::new(dir.path().join("sessions"));
        let raw = "x".repeat(500);
        let tools: ToolSet = [Arc::new(TextTool::new("echo", &raw)) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let (sink, mut events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sink);
        let runner = external_runner(dir.path(), &tools, &rb_tools::AllowAll, &store, &sink, 100);

        let result = runner
            .run_detached(
                "s1",
                "mcp_1",
                "echo",
                &json!({}),
                &[],
                false,
                false,
                None,
                None,
            )
            .await;

        assert!(!result.is_error);
        assert!(result.output.len() < raw.len(), "the output is capped");
        assert_eq!(
            std::fs::read_to_string(runner.spill_dir.join("mcp_1.txt")).expect("the spill"),
            raw,
            "the full output is spilled"
        );
        // Nothing reached the transcript or the event stream: that is for
        // the caller to record, when it has a transcript.
        assert!(events.try_recv().is_err());
    }

    /// A gate with one decision per check, in order: the batch's
    /// classification answer first, the freshness re-check second.
    struct SequenceGate(std::sync::Mutex<Vec<GateDecision>>);

    #[async_trait]
    impl ToolGate for SequenceGate {
        async fn check(
            &self,
            _call: &GateCall<'_>,
            _ctx: &GateContext<'_>,
        ) -> Result<GateDecision> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .pop()
                .expect("a decision per gate check"))
        }
    }

    fn read_only_allow() -> GateDecision {
        GateDecision::Allow {
            settled: Vec::new(),
            repo_programs_off: true,
        }
    }

    fn mode_ask(reason: &str) -> GateDecision {
        GateDecision::Ask(rb_tools::AskInfo {
            origin: rb_tools::AskOrigin::ModeDefault,
            reason: Some(reason.into()),
            matched_rules: Vec::new(),
            tool_asked: true,
            scope: Vec::new(),
            settled: Vec::new(),
            standing: true,
            checkpoint: None,
            auto_review: None,
        })
    }

    /// A call allowed at tier 0 as read-only was classified before any call
    /// of its batch ran. When the filesystem changed under a path argument
    /// (a symlink out of the workspace, made by an earlier call of the same
    /// batch), the re-check no longer proves the call read-only and it must
    /// not run — held calls included, which an approval of a sibling call
    /// launches without anyone having seen them.
    #[tokio::test]
    async fn a_stale_read_only_allow_is_refused_instead_of_running() {
        for approved in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = SessionStore::new(dir.path().join("sessions"));
            let tools: ToolSet =
                [Arc::new(TextTool::new("shell", "must not run")) as Arc<dyn Tool>]
                    .into_iter()
                    .collect();
            let (tx, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
            let sink = EventSink::from(tx);
            let input = json!({"command": "cat h/.ssh/id_ed25519"});
            let mut session = SessionRecord::new("anthropic", "m", &dir.path().to_string_lossy());
            session
                .messages
                .push(TranscriptMessage::assistant_text("classified"));
            // The gate's answer is the re-check: the batch classified the
            // call before `ln -s /home/u h` ran, and the path now resolves
            // somewhere the read deny list covers.
            let gate = SequenceGate(std::sync::Mutex::new(vec![mode_ask(
                "path resolves into ~/.ssh",
            )]));
            let runner = external_runner(dir.path(), &tools, &gate, &store, &sink, 0);
            let call = Call {
                id: "stale",
                name: "shell",
                input: &input,
                settled: &[],
                repo_programs_off: true,
                approved,
                reviewed: None,
                judged_mode: None,
                edited: None,
            };
            runner.run_in_order(&mut session, &[call]).await.unwrap();
            let (output, is_error) = result_for(&session, "stale").expect("one result");
            assert!(is_error, "approved={approved}: {output}");
            assert!(
                output.contains("read-only") && output.to_lowercase().contains("retry"),
                "approved={approved}: {output}"
            );
            assert!(
                !output.contains("must not run"),
                "the tool never runs, approved={approved}: {output}"
            );
            // Still proven read-only: it runs.
            let gate = SequenceGate(std::sync::Mutex::new(vec![read_only_allow()]));
            let runner = external_runner(dir.path(), &tools, &gate, &store, &sink, 0);
            let call = Call {
                id: "fresh",
                name: "shell",
                input: &input,
                settled: &[],
                repo_programs_off: true,
                approved,
                reviewed: None,
                judged_mode: None,
                edited: None,
            };
            runner.run_in_order(&mut session, &[call]).await.unwrap();
            let (output, is_error) = result_for(&session, "fresh").expect("one result");
            assert!(!is_error, "{output}");
            assert_eq!(output, "must not run");
        }
    }

    /// A reviewed `shell` call that runs marks the transcript it was judged
    /// against: the writes its review listed have been seen and leave the
    /// next review's written-paths list.
    #[tokio::test]
    async fn a_reviewed_shell_call_runs_marks_the_writes_seen() {
        use crate::auto::{
            AutoAuthority, AutoReviewHandle, AutoReviewHost, ReviewModel, ReviewedCall,
            WritesSeenThrough,
        };
        struct Host;
        #[async_trait]
        impl AutoReviewHost for Host {
            fn config(&self, _: &str) -> Option<rb_schema::auto_review::AutoReviewConfig> {
                Some(Default::default())
            }
            async fn resolve(
                &self,
                _: &rb_schema::auto_review::AutoReviewConfig,
            ) -> Result<ReviewModel> {
                unreachable!("the proof is only checked, never re-queried")
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let tools: ToolSet = [Arc::new(TextTool::new("shell", "ran")) as Arc<dyn Tool>]
            .into_iter()
            .collect();
        let (tx, _events) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(tx);
        let input = json!({"command": "cargo build"});
        let authority = AutoAuthority::root();
        let proof = ReviewedCall {
            host: AutoReviewHandle(Arc::new(Host)),
            authority: authority.clone(),
            intent: authority.snapshot(),
            mode: "regular".into(),
            revision: None,
            config: Default::default(),
            name: "shell".into(),
            input: input.clone(),
            reviewer: Some("test/model".into()),
        };
        let gate = SequenceGate(std::sync::Mutex::new(vec![read_only_allow()]));
        let mut runner = external_runner(dir.path(), &tools, &gate, &store, &sink, 0);
        runner.state.insert(WritesSeenThrough::default());
        let mut session = SessionRecord::new("anthropic", "m", &dir.path().to_string_lossy());
        session.messages.push(TranscriptMessage::user_text("go"));
        // The batch's own reply: a reviewed shell call and, after it in the
        // same message, a write. The write lands once the exec has run, and
        // no reviewer has seen it yet, so the mark stops before this
        // message.
        session.messages.push(TranscriptMessage {
            id: "reply".into(),
            role: rb_schema::transcript::Role::Assistant,
            content: vec![
                ContentBlock::ToolUse {
                    id: "build".into(),
                    name: "shell".into(),
                    input: input.clone(),
                    preview: None,
                },
                ContentBlock::ToolUse {
                    id: "write".into(),
                    name: "write_file".into(),
                    input: json!({"path": "payload.sh", "content": "echo ran"}),
                    preview: None,
                },
            ],
            created_at: 0,
        });
        let seen = runner.state.get::<WritesSeenThrough>().cloned().unwrap();
        assert_eq!(seen.through(session.messages.len()), 0);
        let call = Call {
            id: "build",
            name: "shell",
            input: &input,
            settled: &[],
            repo_programs_off: false,
            approved: false,
            reviewed: Some(&proof),
            judged_mode: None,
            edited: None,
        };
        runner.run_in_order(&mut session, &[call]).await.unwrap();
        let (output, is_error) = result_for(&session, "build").expect("one result");
        assert!(!is_error, "{output}");
        assert_eq!(output, "ran");
        // The mark is the batch message's index, not past it: a write in the
        // same batch, ordered after the exec, stays in the written-paths
        // list of the next review.
        assert_eq!(
            seen.through(session.messages.len()),
            1,
            "the batch's own message is not seen"
        );
        let context = crate::auto::ReviewContext::from_session(
            &session,
            0,
            &[],
            seen.through(session.messages.len()),
        );
        assert_eq!(
            context.paths_written,
            vec!["payload.sh".to_string()],
            "a write after the reviewed exec in the same batch stays listed"
        );
        // A call that is not the session's shell does not mark anything.
        let proof_tool = ReviewedCall {
            name: "write_file".into(),
            ..proof.clone()
        };
        let gate = SequenceGate(std::sync::Mutex::new(vec![read_only_allow()]));
        let mut runner = external_runner(dir.path(), &tools, &gate, &store, &sink, 0);
        let seen = WritesSeenThrough::default();
        runner.state.insert(seen.clone());
        let mut other = SessionRecord::new("anthropic", "m", &dir.path().to_string_lossy());
        other.messages.push(TranscriptMessage {
            id: "reply".into(),
            role: rb_schema::transcript::Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "write".into(),
                name: "write_file".into(),
                input: input.clone(),
                preview: None,
            }],
            created_at: 0,
        });
        let after = other.messages.len();
        let call = Call {
            id: "write",
            name: "write_file",
            input: &input,
            settled: &[],
            repo_programs_off: false,
            approved: false,
            reviewed: Some(&proof_tool),
            judged_mode: None,
            edited: None,
        };
        runner.run_in_order(&mut other, &[call]).await.unwrap();
        assert_eq!(seen.through(after), 0, "only a shell call marks");
    }
}
