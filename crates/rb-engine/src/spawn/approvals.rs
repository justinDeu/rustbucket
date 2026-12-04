//! Settle child approvals without reconstructing the child's turn as a lead turn.

use crate::*;
use anyhow::bail;
use rb_agent::agents::{ApprovalRouting, ChildPlan};
use rb_agent::turn::{AskCall, HeldCall, TurnInput, TurnSetup, check_edit};

impl Engine {
    pub(crate) async fn child_approved_input(
        &self,
        plan: &ChildPlan,
        setup: &TurnSetup,
        session: &SessionHandle,
        asks: Vec<AskCall>,
        held: Vec<HeldCall>,
        sink: &UnboundedSender<ServerEvent>,
    ) -> Result<TurnInput> {
        let display_session = match plan.agent.permission.approvals {
            ApprovalRouting::Bubble => &plan.lineage.root_session_id,
            ApprovalRouting::Local => &plan.child_session_id,
        };
        let mut answers = Vec::new();
        let mut edited = HashMap::new();
        let mut comments = Vec::new();
        let mut resolved = Vec::new();
        // Keep the batch atomic, but ask every item explicitly. Answering a
        // sibling's card cannot settle an item this child has not shown yet.
        for ask in &asks {
            if !ask.item.choices.is_empty() {
                bail!(
                    "A child cannot change its permission mode or hand off a plan through approval; return the plan to the parent instead. The call did not run."
                );
            }
            let mut item = ask.item.clone();
            item.cwd = Some(plan.cwd.to_string_lossy().into_owned());
            item.reason = format!(
                "Agent {} ({}): {}",
                plan.agent.name, plan.child_session_id, item.reason
            );
            let mut pending = ask.pending.clone();
            let roots = session.lock().await.workspace_roots.clone();
            let preview_context = rb_tools::ToolContext {
                session_id: plan.child_session_id.clone(),
                tool_use_id: pending.tool_use_id.clone(),
                roots: rb_tools::scope::ScopeRoots::new(&plan.cwd, &roots, None),
                state: setup.state.clone(),
                ..rb_tools::ToolContext::new(&plan.cwd)
            };
            if pending.tool_name == "edit_file" {
                // Prepare against authorized roots only, not a path the model
                // merely named. The tool validates this revision at execution.
                item.preview =
                    rb_tools::edit_file::prepare_approval(&pending.args, &preview_context);
                if item.preview.is_none() {
                    item.reason.push_str(" Proposed diff unavailable: file is outside authorized write scope, missing, too large, or the edit cannot be prepared. Inspect the full arguments before deciding.");
                }
            }
            // The display session has no child transcript. Carry the exact
            // proposed change with this independent card instead of pointing
            // at a diff that only exists in the child's log.
            item.has_preview = item.preview.as_ref().is_some_and(|preview| {
                preview.tool_use_id == ask.pending.tool_use_id
                    && preview.args == ask.pending.args
                    && !preview.text.is_empty()
            });
            if !item.has_preview {
                item.preview = None;
            }
            let decision = loop {
                self.announce_approval_pending(
                    &plan.child_session_id,
                    &[(pending.tool_use_id.clone(), item.clone())],
                )
                .await;
                let decision = self.wait_standalone_approval(display_session, item.clone(), &setup.cancel).await
                    .map_err(|reason| {
                        if reason.starts_with(rb_schema::approval::NO_APPROVER_PREFIX) {
                            anyhow!("The child agent stopped before it finished: a tool call needed an approval that nobody could give ({}). The call did not run. {reason}", ask.item.tool_name)
                        } else {
                            anyhow!(reason)
                        }
                    })?;
                if decision.approved
                    && pending.tool_name == "edit_file"
                    && let Some(input) = decision.input.as_ref()
                    && *input != pending.args
                {
                    let edit = check_edit(&pending.tool_name, &pending.args, input)
                        .map_err(|why| anyhow!(why))?;
                    pending.args = edit.input.clone();
                    edited.insert(pending.tool_use_id.clone(), edit);
                    item.args = pending.args.clone();
                    item.preview =
                        rb_tools::edit_file::prepare_approval(&pending.args, &preview_context);
                    item.has_preview = item.preview.is_some();
                    item.approval_id = uuid::Uuid::new_v4().to_string();
                    item.reason.push_str(" Arguments edited; inspect the regenerated proposed diff and approve again.");
                    continue;
                }
                break decision;
            };
            if setup.cancel.is_cancelled() {
                bail!("Child cancelled while waiting for approval. The calls did not run.");
            }
            resolved.push(ApprovalResolvedItem {
                tool_use_id: ask.pending.tool_use_id.clone(),
                decision: if decision.approved {
                    "approved"
                } else {
                    "denied"
                }
                .to_string(),
                scope: match decision.scope {
                    ApprovalScope::Once => "once",
                    ApprovalScope::Session => "session",
                    ApprovalScope::Project => "project",
                }
                .to_string(),
            });
            if !decision.approved {
                setup
                    .hooks
                    .approval_resolved(&ApprovalResolvedCtx {
                        session_id: plan.child_session_id.clone(),
                        items: resolved,
                    })
                    .await;
                bail!(
                    "{}",
                    crate::approvals::denied_tool_result(decision.reason.as_deref())
                );
            }
            if let Some(input) = decision.input {
                let edit = check_edit(&pending.tool_name, &pending.args, &input)
                    .map_err(|why| anyhow!(why))?;
                pending.args = edit.input.clone();
                edited.insert(pending.tool_use_id.clone(), edit);
            }
            if decision.scope != ApprovalScope::Once {
                // An answer that names no breadth takes the pattern the
                // card offered.
                answers.push((
                    pending,
                    decision.scope,
                    decision.grant.unwrap_or(GrantBreadth::Prefix),
                ));
            }
            if let Some(reason) = decision.reason.filter(|reason| !reason.trim().is_empty()) {
                comments.push(reason);
            }
        }
        if setup.cancel.is_cancelled() {
            bail!("Child cancelled while waiting for approval. The calls did not run.");
        }
        setup
            .hooks
            .approval_resolved(&ApprovalResolvedCtx {
                session_id: plan.child_session_id.clone(),
                items: resolved,
            })
            .await;
        let runtime = self
            .get_runtime(&plan.child_session_id)
            .await
            .ok_or_else(|| anyhow!("child runtime ended while waiting for approval"))?;
        self.apply_answers(
            &plan.child_session_id,
            session,
            &runtime.engine,
            &answers,
            &plan.cwd,
            sink,
        )
        .await;
        for comment in comments {
            self.inject_queue(&plan.child_session_id).push(
                rb_schema::hook::Note::from_source(
                    "user",
                    rb_schema::hook::NoteSpec::new(
                        format!("approval.{}", uuid::Uuid::new_v4().simple()),
                        comment,
                    )
                    .kind("approval"),
                ),
                false,
            );
        }
        Ok(TurnInput::Approved {
            held: held.clone(),
            held_policy_key: held.first().map(|call| call.policy_key.clone()),
            tool_use_ids: asks
                .iter()
                .map(|ask| ask.pending.tool_use_id.clone())
                .chain(held.iter().map(|call| call.info.tool_use_id.clone()))
                .collect(),
            settled: asks
                .iter()
                .map(|ask| (ask.pending.tool_use_id.clone(), ask.pending.settled.clone()))
                .chain(
                    held.iter()
                        .map(|call| (call.info.tool_use_id.clone(), call.settled.clone())),
                )
                .collect(),
            edited,
            end_turn: false,
        })
    }
}
