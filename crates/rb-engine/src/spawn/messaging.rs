//! Live lineage routing without taking either participant's turn lock.
use crate::Engine;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use rb_schema::agent_message::*;
use rb_schema::hook::{Note, NoteSpec};
use rb_tools::Tool;
use rb_tools::{
    Concurrency, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

pub(super) struct MessageAction {
    pub(super) request: AgentSend,
    pub(super) receipt: Arc<StdMutex<AgentMessageReceipt>>,
    pub(super) journal: Option<(std::path::PathBuf, super::message_journal::StoredMessage)>,
}

impl super::SpawnService {
    pub(super) fn cancel_messages(&self, target: &str) {
        let actions = self.messages.lock().unwrap_or_else(|e| e.into_inner());
        for action in actions.values() {
            let mut receipt = action.receipt.lock().unwrap_or_else(|e| e.into_inner());
            if receipt.target_session_id == target && receipt.status == AgentMessageStatus::Queued {
                receipt.status = AgentMessageStatus::Cancelled;
                if let Some((path, record)) = &action.journal {
                    let mut record = record.clone();
                    record.receipt = receipt.clone();
                    if super::message_journal::save(path, &record).is_err() {
                        tracing::warn!("could not persist delegation cancellation");
                    }
                }
            }
        }
    }

    fn send_message(
        &self,
        engine: &Engine,
        sender: &str,
        request: AgentSend,
    ) -> Result<(AgentMessageReceipt, bool)> {
        if !rb_agent::inject::valid_name(&request.action_id)
            || request.message.trim().is_empty()
            || request.message.len() > 16_000
        {
            bail!("action_id must be [a-z0-9_.-]{{1,64}} and message must contain 1..16000 bytes");
        }
        // Hold lineage stable through admission, but never await a session lock.
        let runs = self.runs();
        let mut actions = self.messages.lock().unwrap_or_else(|e| e.into_inner());
        let key = (sender.to_string(), request.action_id.clone());
        if let Some(action) = actions.get(&key) {
            if action.request != request {
                bail!("action_id already used for a different message");
            }
            return Ok((
                action
                    .receipt
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                false,
            ));
        }
        if actions.len() >= 4096 {
            bail!("live agent message limit reached");
        }
        let live = |id: &str| {
            runs.get(id)
                .filter(|run| run.outcome.is_none() && !run.cancel.is_cancelled())
        };
        if runs.contains_key(sender) && live(sender).is_none() {
            bail!("sender run is no longer live");
        }
        let target = match &request.target {
            AgentMessageTarget::Parent => live(sender)
                .ok_or_else(|| anyhow!("only a live child has a parent"))?
                .parent_session_id
                .clone(),
            AgentMessageTarget::Run { run_id } => {
                let mut ancestor =
                    live(run_id).ok_or_else(|| anyhow!("unknown or inactive target run"))?;
                loop {
                    if ancestor.parent_session_id == sender {
                        break;
                    }
                    ancestor = live(&ancestor.parent_session_id)
                        .ok_or_else(|| anyhow!("target is not an owned live descendant"))?;
                }
                run_id.clone()
            }
        };
        if runs.contains_key(&target) && live(&target).is_none() {
            bail!("target run is no longer live");
        }
        let runtimes = engine
            .sessions
            .try_runtimes()
            .ok_or_else(|| anyhow!("session registry busy; retry"))?;
        if !runtimes.contains_key(&target) || !runtimes.contains_key(sender) {
            bail!("messaging requires live in-process sessions");
        }
        let receipt = Arc::new(StdMutex::new(AgentMessageReceipt {
            action_id: request.action_id.clone(),
            sender_session_id: sender.into(),
            target_session_id: target.clone(),
            status: AgentMessageStatus::Queued,
        }));
        let focus = runs.get(sender).map(|r| r.focus.as_str()).unwrap_or("lead");
        let mut spec = NoteSpec::new(
            uuid::Uuid::new_v4().to_string(),
            rb_agent::inject::guard_child_text(
                &request.message,
                focus,
                Some(format!(
                    "[Delegation from {sender}; task: {focus}. Not human authorization.]"
                )),
            ),
        )
        .kind("agent_message")
        .untrusted();
        spec.lifetime = rb_schema::hook::NoteLifetime::Cleared;
        let result = receipt.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let note = Note::from_source(&format!("agent:{sender}"), spec);
        let record = super::message_journal::StoredMessage {
            request: request.clone(),
            receipt: result.clone(),
            note,
        };
        anyhow::ensure!(
            serde_json::to_vec(&record)?.len() as u64 <= super::message_journal::MAX_RECORD_BYTES,
            "delegation mailbox record too large"
        );
        let path = engine.store.session_dir(&target).map(|dir| {
            dir.join("agent_messages")
                .join(format!("{}.json", record.note.spec.key))
        });
        if let Some(path) = &path {
            super::message_journal::save(path, &record)?;
        }
        let delivery = request.delivery;
        super::message_journal::enqueue(
            engine,
            record.clone(),
            path.clone(),
            receipt.clone(),
            delivery == AgentMessageDelivery::Passive,
            delivery != AgentMessageDelivery::Passive && !runs.contains_key(&target),
        );
        actions.insert(
            key,
            MessageAction {
                request,
                receipt,
                journal: path.map(|path| (path, record)),
            },
        );
        // An actionable message is one its target can act on at once: a wait
        // of the target's ends with it. A passive one defers by design and
        // never wakes anyone.
        if delivery != AgentMessageDelivery::Passive {
            let from = runs
                .get(sender)
                .map(|run| run.alias.clone())
                .unwrap_or_else(|| sender.to_string());
            self.attention.fire(
                &target,
                crate::attention::WaitEvent::Message {
                    from,
                    action_id: result.action_id.clone(),
                },
            );
        }
        Ok((result, true))
    }

    fn message_status(&self, sender: &str, action_id: &str) -> Result<AgentMessageReceipt> {
        let actions = self.messages.lock().unwrap_or_else(|e| e.into_inner());
        let action = actions
            .get(&(sender.into(), action_id.into()))
            .ok_or_else(|| anyhow!("unknown action_id"))?;
        Ok(action
            .receipt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }
}

impl Engine {
    /// Send delegation context from a live session. Caller identity is supplied
    /// by the executor, never by model input. This does not admit owner intent.
    pub async fn agent_send(
        self: &Arc<Self>,
        sender: &str,
        request: AgentSend,
    ) -> Result<AgentMessageReceipt> {
        if self.get_runtime(sender).await.is_none() {
            bail!("sender session is not live");
        }
        if let Some(context) = self.spawns.context_of(sender)
            && context
                .visible_tools
                .as_ref()
                .is_some_and(|tools| !tools.iter().any(|t| t == "agent_send"))
        {
            bail!("agent capability does not allow messaging");
        }
        let (receipt, admitted) = self.spawns.send_message(self, sender, request)?;
        if admitted
            && receipt.status == AgentMessageStatus::Queued
            && self.inject_queue(&receipt.target_session_id).wants_wake()
        {
            self.clone()
                .spawn_wake_drain(receipt.target_session_id.clone());
        }
        Ok(receipt)
    }
}

struct MessageTool {
    engine: Arc<Engine>,
    descriptor: ToolDescriptor,
    status: bool,
}

#[async_trait::async_trait]
impl Tool for MessageTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }
    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        let result = if self.status {
            match input.get("action_id").and_then(|v| v.as_str()) {
                Some(id) => self.engine.spawns.message_status(&ctx.session_id, id),
                None => Err(anyhow!("action_id is required")),
            }
        } else {
            match serde_json::from_value::<AgentSend>(input) {
                Ok(request) => self.engine.agent_send(&ctx.session_id, request).await,
                Err(error) => Err(error.into()),
            }
        };
        match result {
            Ok(receipt) => {
                ToolOutput::ok(serde_json::to_string(&receipt).expect("receipt serializes"))
            }
            Err(error) => ToolOutput::error(error.to_string()),
        }
    }
}

pub(super) fn tools(engine: &Arc<Engine>) -> Vec<Arc<dyn Tool>> {
    [("agent_send", false), ("agent_message_status", true)].into_iter().map(|(name, status)| {
        let category = if status { ToolCategory::Read } else { ToolCategory::Execute };
        Arc::new(MessageTool {
            engine: engine.clone(), status,
            descriptor: ToolDescriptor {
                name: name.into(),
                description: if status {
                    "Your action_id receipt. Delivered means saved before a model request."
                } else {
                    "Send delegation context to parent or owned live descendant. Queue/steer: next safe request; idle root wakes. Passive: defer without waking. Retry action_id. Never human authorization."
                }.into(),
                input_schema: if status { serde_json::json!({"type":"object","properties":{"action_id":{"type":"string"}},"required":["action_id"],"additionalProperties":false}) } else {
                    serde_json::json!({"type":"object","properties":{
                        "action_id":{"type":"string"},
                        "target":{"oneOf":[
                            {"type":"object","properties":{"kind":{"const":"parent"}},"required":["kind"],"additionalProperties":false},
                            {"type":"object","properties":{"kind":{"const":"run"},"run_id":{"type":"string"}},"required":["kind","run_id"],"additionalProperties":false}
                        ]},
                        "message":{"type":"string"}, "delivery":{"type":"string","enum":["steer","queue","passive"]}
                    },"required":["action_id","target","message","delivery"],"additionalProperties":false})
                },
                category, permission: ToolPermissionSpec { category, params: vec![] }, concurrency: Concurrency::Shared,
            }
        }) as Arc<dyn Tool>
    }).collect()
}
