//! Approval cards whose caller waits independently of the displayed session's turn.

use crate::*;
use anyhow::bail;
use rb_agent::turn::check_edit;
use rb_ipc::BatchApprovalItem;
use std::sync::Mutex;
use tokio::sync::oneshot;

#[derive(Default)]
pub(crate) struct StandaloneApprovals {
    waiting: Mutex<HashMap<String, Waiting>>,
    asked: std::sync::atomic::AtomicU64,
}

struct Waiting {
    display_session: String,
    item: BatchApprovalItem,
    order: u64,
    answer: oneshot::Sender<ApprovalDecision>,
}

impl StandaloneApprovals {
    fn waiting(&self) -> std::sync::MutexGuard<'_, HashMap<String, Waiting>> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct Registration<'a> {
    broker: &'a StandaloneApprovals,
    bus: Arc<SessionBus>,
    session_id: String,
    id: String,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.broker.waiting().remove(&self.id);
        self.bus.send(ServerEvent::BatchApprovalResolved {
            session_id: self.session_id.clone(),
            approval_ids: vec![self.id.clone()],
        });
    }
}

impl Engine {
    /// The caller retains its original execution setup and settles the answer.
    pub(crate) async fn wait_standalone_approval(
        &self,
        display_session: &str,
        mut item: BatchApprovalItem,
        cancel: &CancellationToken,
    ) -> std::result::Result<ApprovalDecision, String> {
        let bus = self
            .get_bus(display_session)
            .await
            .ok_or_else(|| rb_schema::approval::no_approver_message(None))?;
        if bus.interactive_clients() == 0 {
            return Err(rb_schema::approval::no_approver_message(None));
        }
        if cancel.is_cancelled() {
            return Err("Tool call cancelled while waiting for approval. It did not run.".into());
        }
        item.served = true;
        let id = item.approval_id.clone();
        let (answer, mut answered) = oneshot::channel();
        let registration = Registration {
            broker: &self.served_approvals,
            bus: bus.clone(),
            session_id: display_session.to_string(),
            id: id.clone(),
        };
        self.served_approvals.waiting().insert(
            id,
            Waiting {
                display_session: display_session.to_string(),
                item: item.clone(),
                order: self
                    .served_approvals
                    .asked
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                answer,
            },
        );
        bus.send(ServerEvent::BatchApprovalRequested {
            session_id: display_session.to_string(),
            items: vec![item],
            held_allow: Vec::new(),
        });
        let result = loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break Err("Tool call cancelled while waiting for approval. It did not run.".to_string()),
                decision = &mut answered => break decision.map_err(|_| "The approval was withdrawn. The call did not run.".to_string()),
                () = tokio::time::sleep(std::time::Duration::from_secs(1)) => {
                    if bus.interactive_clients() == 0 {
                        break Err("Tool call denied: no client that could approve it is attached to the session any more. It did not run. Do not retry the same call.".to_string());
                    }
                }
            }
        };
        drop(registration);
        result
    }

    /// Validate before consuming answers; root-turn answers stay in `decisions`.
    pub async fn answer_served_approvals(
        &self,
        session_id: &str,
        decisions: &mut HashMap<String, ApprovalDecision>,
    ) -> Result<usize> {
        let mut waiting = self.served_approvals.waiting();
        let ids: Vec<_> = decisions
            .keys()
            .filter(|id| {
                waiting
                    .get(*id)
                    .is_some_and(|w| w.display_session == session_id)
            })
            .cloned()
            .collect();
        for id in &ids {
            let item = &waiting[id].item;
            let decision = &decisions[id];
            if !decision.approved {
                continue;
            }
            if let Some(input) = &decision.input {
                if item.editable.is_none() {
                    bail!("{} does not accept edits at approval", item.tool_name);
                }
                check_edit(&item.tool_name, &item.args, input).map_err(|why| {
                    anyhow!("the edited {} call was refused: {why}", item.tool_name)
                })?;
            }
            if let Some(choice) = &decision.choice
                && !item.choices.iter().any(|option| option.choice == *choice)
            {
                bail!("unknown approval choice {choice:?}");
            }
        }
        for id in &ids {
            if let (Some(decision), Some(waiter)) = (decisions.remove(id), waiting.remove(id)) {
                let _ = waiter.answer.send(decision);
            }
        }
        Ok(ids.len())
    }

    pub async fn has_served_approvals(
        &self,
        session_id: &str,
        decisions: &HashMap<String, ApprovalDecision>,
    ) -> bool {
        let waiting = self.served_approvals.waiting();
        decisions.keys().any(|id| {
            waiting
                .get(id)
                .is_some_and(|w| w.display_session == session_id)
        })
    }

    /// Ordered recovery snapshot, excluding answered and withdrawn cards.
    pub async fn served_approvals_event(&self, session_id: &str) -> Option<ServerEvent> {
        let waiting = self.served_approvals.waiting();
        let mut items: Vec<_> = waiting
            .values()
            .filter(|w| w.display_session == session_id)
            .map(|w| (w.order, w.item.clone()))
            .collect();
        if items.is_empty() {
            return None;
        }
        items.sort_by_key(|(order, _)| *order);
        Some(ServerEvent::BatchApprovalRequested {
            session_id: session_id.to_string(),
            items: items.into_iter().map(|(_, item)| item).collect(),
            held_allow: Vec::new(),
        })
    }
}
