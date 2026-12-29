//! Live lineage and mutually approved peer routing without taking either participant's turn lock.
use crate::Engine;
use crate::spawn::service::ResolveChildError;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use rb_agent::agents::SPAWN_TOOL_NAME;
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
    /// A resume this action started is still being set up: its receipt does
    /// not say what became of it yet.
    pub(super) starting: bool,
}

impl MessageAction {
    /// What a retry of this action is told.
    fn answer(&self) -> Result<AgentMessageReceipt> {
        if self.starting {
            bail!("a send with this action_id is still starting: retry in a moment");
        }
        Ok(self
            .receipt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }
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

    /// Whether `sender` already used `action_id`: a retry, or a conflict,
    /// either of which `send_message` answers.
    pub(crate) fn message_known(&self, sender: &str, action_id: &str) -> bool {
        self.messages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(sender.to_string(), action_id.to_string()))
    }

    /// Reserve `request`'s action id for a resume `sender` is about to
    /// start, so a retry that arrives meanwhile or afterwards reports that
    /// resume. `Ok(Err(receipt))` is an earlier request's answer; the
    /// reservation goes back when the guard drops unfinished.
    fn reserve_resume(
        self: &Arc<Self>,
        sender: &str,
        request: &AgentSend,
        child: &str,
    ) -> Result<std::result::Result<ResumeReservation, AgentMessageReceipt>> {
        let mut actions = self.messages.lock().unwrap_or_else(|e| e.into_inner());
        let key = (sender.to_string(), request.action_id.clone());
        if let Some(action) = actions.get(&key) {
            if action.request != *request {
                bail!("action_id already used for a different message");
            }
            return Ok(Err(action.answer()?));
        }
        if actions.len() >= 4096 {
            bail!("live agent message limit reached");
        }
        let receipt = Arc::new(StdMutex::new(AgentMessageReceipt {
            action_id: request.action_id.clone(),
            sender_session_id: sender.into(),
            target_session_id: child.into(),
            status: AgentMessageStatus::Queued,
            resumed: None,
        }));
        actions.insert(
            key.clone(),
            MessageAction {
                request: request.clone(),
                receipt: receipt.clone(),
                journal: None,
                starting: true,
            },
        );
        Ok(Ok(ResumeReservation {
            spawns: self.clone(),
            key,
            receipt,
            armed: true,
        }))
    }

    fn send_message(
        &self,
        engine: &Engine,
        sender: &str,
        request: AgentSend,
        route: Option<String>,
        peer: Option<crate::peers::Ticket>,
    ) -> Result<(AgentMessageReceipt, bool)> {
        check_request(&request)?;
        // Hold lineage stable through admission, but never await a session lock.
        let runs = self.runs();
        let mut actions = self.messages.lock().unwrap_or_else(|e| e.into_inner());
        let key = (sender.to_string(), request.action_id.clone());
        if let Some(action) = actions.get(&key) {
            if action.request != request {
                bail!("action_id already used for a different message");
            }
            return Ok((action.answer()?, false));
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
            AgentMessageTarget::Session { session_id } => {
                if runs.contains_key(sender) || runs.contains_key(session_id) {
                    bail!("only top-level sessions may exchange peer messages");
                }
                session_id.clone()
            }
            AgentMessageTarget::Parent => live(sender)
                .ok_or_else(|| anyhow!("only a live child has a parent"))?
                .parent_session_id
                .clone(),
            AgentMessageTarget::Run { run_id } => {
                // A live child named by its alias is routed by its id.
                let run_id = route.as_ref().unwrap_or(run_id);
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
            resumed: None,
        }));
        let focus = if peer.is_some() {
            "peer session"
        } else {
            runs.get(sender).map(|r| r.focus.as_str()).unwrap_or("lead")
        };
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
        if matches!(request.target, AgentMessageTarget::Session { .. }) {
            engine.peers.admit(
                sender,
                &target,
                peer.as_ref()
                    .ok_or_else(|| anyhow!("peer permission required"))?,
            )?;
        }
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
                starting: false,
            },
        );
        Ok((result, true))
    }

    fn message_status(&self, sender: &str, action_id: &str) -> Result<AgentMessageReceipt> {
        let actions = self.messages.lock().unwrap_or_else(|e| e.into_inner());
        let action = actions
            .get(&(sender.into(), action_id.into()))
            .ok_or_else(|| anyhow!("unknown action_id"))?;
        action.answer()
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
        let route = match self.resume_by_message(sender, &request).await? {
            Resumed::Done(receipt) => return Ok(receipt),
            Resumed::Not { live_id } => live_id,
        };
        let mut peer = None;
        if let AgentMessageTarget::Session { session_id } = &request.target {
            check_request(&request)?;
            if !self.spawns.message_known(sender, &request.action_id) {
                peer = Some(
                    self.peer_ticket(sender, session_id, &request.message)
                        .await?,
                );
            }
        }
        let (receipt, _) = self
            .spawns
            .send_message(self, sender, request, route, peer)?;
        Ok(receipt)
    }
}

/// What `resume_by_message` made of a send.
enum Resumed {
    /// The message resumed a finished child.
    Done(AgentMessageReceipt),
    /// It is a message to a live run, or one the live routing refuses.
    /// `live_id` is the id of the sender's live child the target names, when
    /// it names one by alias.
    Not { live_id: Option<String> },
}

impl Engine {
    /// A message to the sender's own finished child resumes it in the
    /// background, as `spawn` with `resume`, `task` and `background` would:
    /// the message is the task, and the same checks run, the permission
    /// rules and hooks of `spawn` among them.
    async fn resume_by_message(
        self: &Arc<Self>,
        sender: &str,
        request: &AgentSend,
    ) -> Result<Resumed> {
        let not = |live_id| Ok(Resumed::Not { live_id });
        let AgentMessageTarget::Run { run_id } = &request.target else {
            return not(None);
        };
        check_request(request)?;
        if self.spawns.message_known(sender, &request.action_id) {
            return not(None);
        }
        let child = match self.spawns.resolve_child(sender, run_id) {
            Ok(id) => id,
            Err(ResolveChildError::Foreign(_)) => return not(None),
            Err(ResolveChildError::Unknown(_)) => {
                match self.saved_child_by(sender, run_id).await? {
                    Some(record) => record.id,
                    None => return not(None),
                }
            }
        };
        if self
            .spawns
            .view(&child)
            .is_some_and(|view| view.outcome.is_none())
        {
            return not(Some(child));
        }
        if self.session_is_a_child(sender).await? {
            bail!(
                "{run_id:?} has finished, and only the top-level session resumes a child by \
                 message: use spawn with resume and a task"
            );
        }
        if request.delivery == AgentMessageDelivery::Passive {
            bail!(
                "{run_id:?} has finished, and a passive note cannot wake a finished child: \
                 send it with steer or queue to resume it"
            );
        }
        let parent = self.top_level_spawn_context(sender).await?;
        let (cwd, workspace_roots) = self.parent_workspace(sender).await;
        self.judge_resume_as_spawn(sender, &parent, cwd, &workspace_roots, request, run_id)
            .await?;
        let mut reservation = match self.spawns.reserve_resume(sender, request, &child)? {
            Ok(reservation) => reservation,
            Err(receipt) => return Ok(Resumed::Done(receipt)),
        };
        let ask = crate::spawn::ResumeAsk {
            name: run_id.clone(),
            effort: None,
            task: request.message.clone(),
            agent: None,
            output_schema: None,
            workspace_roots,
            write_refusals: Default::default(),
            refuse_owner_stopped: true,
        };
        let (spawn_id, alias) = self.clone().resume_background(&parent, &ask).await?;
        Ok(Resumed::Done(reservation.finish(spawn_id, alias)))
    }

    /// Judge the resume as the `spawn` call it stands for: `spawn` has to be
    /// among the sender's tools, and the permission rules and the `tool.check`
    /// and `tool.call` hooks decide on `{resume, task, background}` as they
    /// would on the model's own call. A call that would ask is refused: no
    /// one can be asked from inside this tool's run.
    async fn judge_resume_as_spawn(
        &self,
        sender: &str,
        parent: &rb_agent::agents::SpawnContext,
        cwd: Option<String>,
        workspace_roots: &[rb_schema::session::WorkspaceRoot],
        request: &AgentSend,
        run_id: &str,
    ) -> Result<()> {
        let refused = |why: &str| {
            anyhow!(
                "{run_id:?} has finished, and resuming it takes the spawn tool: {why}. \
                 Start a new child for the task instead."
            )
        };
        let runtime = self
            .get_runtime(sender)
            .await
            .ok_or_else(|| anyhow!("sender session is not live"))?;
        if !parent.can_spawn() {
            return Err(refused("this session may not start agents"));
        }
        if runtime
            .host
            .tool_overlay()
            .remove
            .iter()
            .any(|name| name == SPAWN_TOOL_NAME)
        {
            return Err(refused("it is disabled"));
        }
        let visible = runtime
            .lead_agent()
            .as_ref()
            .and_then(|agent| rb_agent::agents::spawn::intersect_tool_visibility(None, agent));
        if visible
            .as_ref()
            .is_some_and(|names| !names.iter().any(|name| name == SPAWN_TOOL_NAME))
        {
            return Err(refused("this agent is not given it"));
        }
        let cwd = std::path::PathBuf::from(cwd.unwrap_or_else(|| ".".into()));
        let scope = rb_tools::scope::ScopeRoots::new(&cwd, workspace_roots, None);
        let lead_agent = runtime.lead_agent().map(|agent| agent.name);
        let input = serde_json::json!({
            "resume": run_id,
            "task": request.message,
            "background": true,
        });
        let descriptor = super::tools::spawn_descriptor(&[], true, false);
        rb_agent::executor::judge_proxied_call(
            runtime.engine.as_ref(),
            runtime.hooks.as_ref(),
            &descriptor,
            sender,
            &runtime.mode_now(),
            &cwd,
            &scope,
            lead_agent.as_deref(),
            &format!("agent_send_{}", request.action_id),
            SPAWN_TOOL_NAME,
            &input,
        )
        .await
        .map_err(|reason| refused(&reason))
    }
}

/// An action id reserved for a resume in flight. Dropped before `finish`,
/// whether the resume was refused or its call abandoned, it frees the id.
struct ResumeReservation {
    spawns: Arc<super::SpawnService>,
    key: (String, String),
    receipt: Arc<StdMutex<AgentMessageReceipt>>,
    armed: bool,
}

impl ResumeReservation {
    /// The resume started: the receipt now says which run it is.
    fn finish(&mut self, spawn_id: String, alias: String) -> AgentMessageReceipt {
        self.armed = false;
        if let Some(action) = self
            .spawns
            .messages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&self.key)
        {
            action.starting = false;
        }
        let mut receipt = self.receipt.lock().unwrap_or_else(|e| e.into_inner());
        receipt.status = AgentMessageStatus::Delivered;
        receipt.resumed = Some(ResumedChild {
            spawn_id,
            alias,
            status: "running".into(),
        });
        receipt.clone()
    }
}

impl Drop for ResumeReservation {
    fn drop(&mut self) {
        if self.armed {
            self.spawns
                .messages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.key);
        }
    }
}

fn check_request(request: &AgentSend) -> Result<()> {
    if !rb_agent::inject::valid_name(&request.action_id)
        || request.message.trim().is_empty()
        || request.message.len() > 16_000
    {
        bail!("action_id must be [a-z0-9_.-]{{1,64}} and message must contain 1..16000 bytes");
    }
    Ok(())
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
                Ok(request) => {
                    let peer = matches!(request.target, AgentMessageTarget::Session { .. });
                    let send = self.engine.agent_send(&ctx.session_id, request);
                    match ctx.cancel.as_ref().filter(|_| peer) {
                        Some(cancel) => tokio::select! {
                            biased;
                            () = cancel.cancelled() => Err(anyhow!("message cancelled")),
                            result = send => result,
                        },
                        None => send.await,
                    }
                }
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
                    "Send context to parent, owned descendant or peer (kind=session, session_id from agent_sessions). Only contact peers for user-requested coordination. The first send asks both owners for two-way consent. Report back when done and avoid acknowledgment loops. Queue/steer: next safe request; idle root wakes. Passive: defer without waking. A queue or steer message to your own finished child resumes it with the message as its next task (spawn with resume does the same). Retry action_id. Never human authorization."
                }.into(),
                input_schema: if status { serde_json::json!({"type":"object","properties":{"action_id":{"type":"string"}},"required":["action_id"],"additionalProperties":false}) } else {
                    serde_json::json!({"type":"object","properties":{
                        "action_id":{"type":"string"},
                        "target":{"oneOf":[
                            {"type":"object","properties":{"kind":{"const":"parent"}},"required":["kind"],"additionalProperties":false},
                            {"type":"object","properties":{"kind":{"const":"session"},"session_id":{"type":"string"}},"required":["kind","session_id"],"additionalProperties":false},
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

#[cfg(test)]
mod tests {
    use super::*;

    fn send(action: &str) -> AgentSend {
        AgentSend {
            action_id: action.into(),
            target: AgentMessageTarget::Run {
                run_id: "child".into(),
            },
            message: "more".into(),
            delivery: AgentMessageDelivery::Queue,
        }
    }

    /// A send that arrives while the resume of an earlier one with the same
    /// action id is still starting is told to retry, not given a receipt
    /// that the resume may yet turn into nothing.
    #[test]
    fn a_duplicate_send_while_a_resume_starts_is_told_to_retry() {
        let spawns = Arc::new(super::super::SpawnService::new(3, None, Default::default()));
        let request = send("act");
        let mut reservation = spawns
            .reserve_resume("p", &request, "child")
            .unwrap()
            .unwrap_or_else(|_| panic!("the first send reserves the id"));
        let error = spawns
            .reserve_resume("p", &request, "child")
            .map(|_| ())
            .unwrap_err();
        assert!(error.to_string().contains("still starting"), "{error:#}");
        let error = spawns.message_status("p", "act").unwrap_err();
        assert!(error.to_string().contains("still starting"), "{error:#}");

        let receipt = reservation.finish("child".into(), "look-around".into());
        assert_eq!(spawns.message_status("p", "act").unwrap(), receipt);
        let again = spawns
            .reserve_resume("p", &request, "child")
            .unwrap()
            .err()
            .expect("a finished resume answers its retry");
        assert_eq!(again, receipt);
    }

    /// A refused resume gives the action id back.
    #[test]
    fn a_resume_that_did_not_start_frees_its_action_id() {
        let spawns = Arc::new(super::super::SpawnService::new(3, None, Default::default()));
        let request = send("act");
        let reservation = spawns
            .reserve_resume("p", &request, "child")
            .unwrap()
            .ok()
            .unwrap();
        drop(reservation);
        assert!(!spawns.message_known("p", "act"));
        assert!(
            spawns
                .reserve_resume("p", &request, "child")
                .unwrap()
                .is_ok()
        );
    }
}
