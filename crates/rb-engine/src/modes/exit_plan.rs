//! `exit_plan`: the model's way out of plan mode.
//!
//! Plan mode writes one file, the session's `plan.md`. The model finishes
//! by calling `exit_plan` with the plan. The permission mode asks, the card
//! offers four answers (see [`ApprovalChoice`]), and the engine carries out
//! the one the user picked before the call runs: it saves the plan, switches
//! the mode or starts the fresh session, and leaves a [`PlanOutcome`] in the
//! session's tool state. The tool only reads that outcome back as the
//! result the model sees, so the transcript says what happened.
//!
//! The tool is registered in every mode, so the tool list stays byte-stable
//! for the provider's cache. Outside plan mode its call is never asked about
//! and finds no outcome: it does nothing and says so.

use crate::{Engine, SessionRuntime};
use anyhow::Result;
use async_trait::async_trait;
use rb_agent::host::{PendingApproval, SessionHandle};
use rb_agent::session::SessionRecord;
use rb_agent::turn::AskCall;
use rb_ipc::{ApprovalDecision, ServerEvent};
use rb_schema::approval::{ApprovalChoice, ApprovalChoiceOption};
use rb_tools::Tool;
use rb_tools::plan::PlanFile;
use rb_tools::{Concurrency, ToolCategory, ToolContext, ToolDescriptor, ToolOutput};
use rb_tools::{ToolPermissionSpec, ToolState};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::UnboundedSender;

pub(crate) const EXIT_PLAN_TOOL: &str = "exit_plan";

/// The permission mode `PlanRegular` switches to.
const REGULAR_MODE: &str = "regular";
/// The permission mode `PlanAuto` switches to. Never `dangerous`: that mode
/// starts only with a launch.
const AUTO_MODE: &str = "auto";

/// What the user's answer did, for the call to report to the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlanOutcome {
    /// The plan was approved and the session now runs in `mode`.
    Approved { mode: String },
    /// The plan was approved, but the mode it asked for does not exist.
    /// The session stays in plan mode.
    NoSuchMode { mode: String },
    /// The plan was approved for a fresh session, which carries it out.
    Fresh,
    /// The user wants the plan revised first. They may have said how.
    Feedback(Option<String>),
}

/// The outcomes of the session's `exit_plan` calls that were answered and
/// have not run yet, by tool use id. Lives in the session's [`ToolState`].
#[derive(Default)]
pub(crate) struct PlanOutcomes(std::sync::Mutex<HashMap<String, PlanOutcome>>);

impl PlanOutcomes {
    fn put(&self, tool_use_id: &str, outcome: PlanOutcome) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tool_use_id.to_string(), outcome);
    }

    fn take(&self, tool_use_id: &str) -> Option<PlanOutcome> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tool_use_id)
    }
}

/// A state with the slot `exit_plan` reads its outcomes from.
pub(crate) fn session_state() -> ToolState {
    let mut state = ToolState::for_session();
    state.insert(PlanOutcomes::default());
    state
}

pub(crate) struct ExitPlanTool {
    descriptor: ToolDescriptor,
}

impl ExitPlanTool {
    pub(crate) fn new() -> Self {
        Self {
            descriptor: ToolDescriptor {
                name: EXIT_PLAN_TOOL.to_string(),
                description:
                    "In plan mode, once you know what to do, present the plan for approval. \
                    It must stand alone: what to change, where, in what order, how to check \
                    it. Use ask for clarification when available. Feedback comes back as the \
                    result: revise and call again."
                        .to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "plan": {
                            "type": "string",
                            "description": "The complete plan, in Markdown"
                        }
                    },
                    "required": ["plan"]
                }),
                category: ToolCategory::Read,
                permission: ToolPermissionSpec {
                    category: ToolCategory::Read,
                    params: Vec::new(),
                },
                concurrency: Concurrency::Exclusive,
            },
        }
    }
}

#[async_trait]
impl Tool for ExitPlanTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    fn validate_input(&self, input: &serde_json::Value) -> Result<(), String> {
        if plan_text(input).trim().is_empty() {
            return Err("exit_plan requires a nonempty plan in `plan`.".into());
        }
        Ok(())
    }

    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        if let Err(reason) = self.validate_input(&input) {
            return ToolOutput::error(reason);
        }
        let Some(outcome) = ctx
            .state
            .get::<PlanOutcomes>()
            .and_then(|outcomes| outcomes.take(&ctx.tool_use_id))
        else {
            return ToolOutput::error(
                "exit_plan did nothing: no one approved a plan. It works in plan mode, \
                 where it asks the user to approve. Nothing changed.",
            );
        };
        let saved = ctx
            .state
            .get::<PlanFile>()
            .map(|file| format!(" The plan is saved at {}.", file.path().display()))
            .unwrap_or_default();
        match outcome {
            PlanOutcome::Approved { mode } => ToolOutput::ok(format!(
                "The user approved the plan.{saved} The permission mode is now {mode}. \
                 Carry out the plan."
            )),
            PlanOutcome::NoSuchMode { mode } => ToolOutput::error(format!(
                "The user approved the plan, but there is no permission mode named {mode}, \
                 so the session stays in plan mode.{saved} Tell the user."
            )),
            PlanOutcome::Fresh => ToolOutput::ok(format!(
                "The user approved the plan and a fresh session will carry it out.{saved} \
                 This session is finished. Do nothing more here."
            )),
            PlanOutcome::Feedback(feedback) => {
                let feedback = feedback
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty());
                let said = match feedback {
                    Some(text) => format!("Their feedback:\n{text}"),
                    None => "They gave no feedback. Ask what they want changed.".to_string(),
                };
                ToolOutput::ok(format!(
                    "The user did not approve the plan yet.{saved} The session stays in \
                     plan mode. {said}\n\nRevise the plan, then call exit_plan again."
                ))
            }
        }
    }

    fn approval_choices(&self) -> Vec<ApprovalChoiceOption> {
        let option = |choice, label: &str| ApprovalChoiceOption {
            choice,
            label: label.to_string(),
        };
        vec![
            option(
                ApprovalChoice::PlanRegular,
                "Approve, then ask before edits and commands",
            ),
            option(ApprovalChoice::PlanAuto, "Approve, then run in auto mode"),
            option(ApprovalChoice::PlanFresh, "Approve in a fresh session"),
            option(ApprovalChoice::PlanKeep, "Keep planning, with feedback"),
        ]
    }
}

/// Write `plan` to `path`, creating the directory. The file is replaced.
pub(crate) async fn write_plan(path: &Path, plan: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    // A plan path that has become a link is refused, not followed: the text
    // would land wherever the link points.
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .await?;
    file.write_all(plan.as_bytes()).await?;
    file.flush().await
}

/// The plan text of an `exit_plan` call's input.
fn plan_text(input: &serde_json::Value) -> &str {
    input.get("plan").and_then(|p| p.as_str()).unwrap_or("")
}

/// The first message of the session a fresh-session approval starts. The
/// plan has to carry the work alone: that session has none of the planning.
fn handoff_prompt(plan: &str) -> String {
    format!(
        "Carry out the plan below. It was written and approved in an earlier session that \
         has ended. You have no memory of it, so read the files you need before you change \
         them.\n\n{plan}"
    )
}

/// What settling the answers of a batch changed for the rest of the turn.
#[derive(Default)]
pub(crate) struct PlanSettlement {
    /// The mode the session is in now, when an answer switched it.
    pub mode: Option<String>,
    /// An answer handed the work to a fresh session: the turn ends once the
    /// batch has run.
    pub end_turn: bool,
}

impl Engine {
    /// Where `session_id` keeps its plan: `plan.md` in the session's
    /// directory. The file tools are opened onto the file alone, so the log
    /// beside it is out of their reach.
    pub(crate) fn plan_path(&self, session_id: &str) -> PathBuf {
        self.store.plan_path(session_id)
    }

    /// Give `runtime` the plan file of `session_id`. The directory is not
    /// made here: most sessions never plan. The first write of the plan makes
    /// it, whether the model's `write_file` or the approval that saves it.
    pub(crate) fn install_plan_file(&self, runtime: &mut SessionRuntime, session_id: &str) {
        runtime
            .tool_state
            .insert(PlanFile::new(self.plan_path(session_id)));
    }

    /// Save the plan of every `exit_plan` call among `asks`, which is about
    /// to wait for the user: the plan is on disk while the card is up, so it
    /// is there to read, and to edit by hand, whatever the answer.
    pub(crate) async fn save_asked_plans(&self, session_id: &str, asks: &[AskCall]) {
        for ask in asks
            .iter()
            .filter(|ask| ask.item.tool_name == EXIT_PLAN_TOOL)
        {
            let path = self.plan_path(session_id);
            if let Err(err) = write_plan(&path, plan_text(&ask.item.args)).await {
                tracing::warn!(error = %err, path = %path.display(), "cannot save the plan");
            }
        }
    }

    /// Carry out the answers the user gave to the `exit_plan` calls of an
    /// approved batch, before the calls run: save the plan as approved,
    /// switch the mode or start the fresh session, and leave each call its
    /// outcome. `edited` holds the inputs the user changed.
    pub(crate) async fn settle_plan_answers(
        &self,
        session_id: &str,
        session: &SessionHandle,
        batch: &[(String, PendingApproval)],
        decisions: &HashMap<String, ApprovalDecision>,
        edited: &HashMap<String, rb_agent::turn::EditedInput>,
        sink: &UnboundedSender<ServerEvent>,
    ) -> Result<PlanSettlement> {
        let mut settlement = PlanSettlement::default();
        let Some(runtime) = self.get_runtime(session_id).await else {
            return Ok(settlement);
        };
        let Some(outcomes) = runtime.tool_state.get::<PlanOutcomes>() else {
            return Ok(settlement);
        };
        for (approval_id, pending) in batch {
            if pending.tool_name != EXIT_PLAN_TOOL {
                continue;
            }
            let Some(decision) = decisions.get(approval_id) else {
                continue;
            };
            let choice = decision.choice.unwrap_or(ApprovalChoice::PlanRegular);
            let input = edited
                .get(&pending.tool_use_id)
                .map_or(&pending.args, |edit| &edit.input);
            let plan = plan_text(input);
            let path = self.plan_path(session_id);
            if let Err(err) = write_plan(&path, plan).await {
                tracing::warn!(error = %err, path = %path.display(), "cannot save the plan");
            }
            let outcome = match choice {
                ApprovalChoice::PlanRegular | ApprovalChoice::PlanAuto => {
                    let mode = if choice == ApprovalChoice::PlanAuto {
                        AUTO_MODE
                    } else {
                        REGULAR_MODE
                    };
                    // Auto without a reviewer the user named does not run:
                    // the plan goes on in regular, the session keeps wanting
                    // auto, and the card says why.
                    if !runtime.engine.reviewer_missing(mode).is_empty()
                        && runtime.engine.has_mode(REGULAR_MODE)
                    {
                        for event in self
                            .fall_back_for_reviewer(session_id, mode, REGULAR_MODE)
                            .await?
                        {
                            let _ = sink.send(event);
                        }
                        settlement.mode = Some(REGULAR_MODE.to_string());
                        PlanOutcome::Approved {
                            mode: REGULAR_MODE.to_string(),
                        }
                    } else if runtime.engine.has_mode(mode) {
                        for event in self
                            .set_permission_mode(session_id, mode.to_string())
                            .await?
                        {
                            let _ = sink.send(event);
                        }
                        settlement.mode = Some(mode.to_string());
                        PlanOutcome::Approved {
                            mode: mode.to_string(),
                        }
                    } else {
                        PlanOutcome::NoSuchMode {
                            mode: mode.to_string(),
                        }
                    }
                }
                ApprovalChoice::PlanFresh => {
                    let prompt = handoff_prompt(plan);
                    let fresh = self
                        .start_handoff_session(session_id, session, plan)
                        .await?;
                    let _ = sink.send(ServerEvent::PlanHandoff {
                        source_session_id: session_id.to_string(),
                        session_id: fresh,
                        prompt,
                    });
                    settlement.end_turn = true;
                    PlanOutcome::Fresh
                }
                ApprovalChoice::PlanKeep => PlanOutcome::Feedback(decision.reason.clone()),
            };
            outcomes.put(&pending.tool_use_id, outcome);
        }
        Ok(settlement)
    }

    /// Save a new, empty session that continues `session_id` in the same
    /// directory, with its workspace roots, model and reasoning effort, and
    /// give it the plan. The client opens it.
    async fn start_handoff_session(
        &self,
        session_id: &str,
        session: &SessionHandle,
        plan: &str,
    ) -> Result<String> {
        let fresh = {
            let source = session.lock().await;
            let mut fresh = SessionRecord::new(
                &source.provider_name,
                &source.model_name,
                source.working_dir.as_deref().unwrap_or("."),
            );
            fresh.workspace_roots = source.workspace_roots.clone();
            fresh.reasoning_effort = source.reasoning_effort;
            fresh
        };
        self.log.save(&fresh).await?;
        // The client that opens the fresh session takes its lock.
        self.store.release(&fresh.id).await;
        let path = self.plan_path(&fresh.id);
        if let Err(err) = write_plan(&path, plan).await {
            tracing::warn!(error = %err, path = %path.display(), "cannot save the plan");
        }
        tracing::info!(session_id, fresh = %fresh.id, "plan approved for a fresh session");
        Ok(fresh.id)
    }
}

#[cfg(test)]
mod write_plan_tests {
    use super::write_plan;

    #[tokio::test]
    async fn a_plan_path_that_is_a_link_is_refused_and_its_target_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("init.lua");
        std::fs::write(&target, "keep").unwrap();
        let plan = dir.path().join("sessions/plan.md");
        std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &plan).unwrap();
        assert!(write_plan(&plan, "text").await.is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        std::fs::remove_file(&plan).unwrap();
        write_plan(&plan, "text").await.unwrap();
        assert_eq!(std::fs::read_to_string(&plan).unwrap(), "text");
    }
}
