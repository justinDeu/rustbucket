//! One fresh, owned daemon session per ACP session. Use the same turn
//! boundaries and batch answers as the headless CLI.

use super::agent::{Feed, emit};
use super::mcp::Plugin;
use super::{error, response};
use crate::cli::OnAsk;
use crate::cmd::run::tracker::TurnTracker;
use anyhow::{Result, anyhow, bail, ensure};
use rb_client::client::{DaemonClient, Incoming};
use rb_client::daemon::DaemonPaths;
use rb_engine::config::AppConfig;
use rb_ipc::stream::{Event, FailureKind, ResultSubtype, SessionEvent, SessionState};
use rb_ipc::{ClientKind, ClientRequest, ContentBlock, ServerEvent};
use rb_schema::approval::{ApprovalDecision, BatchApprovalItem};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

struct Pending {
    approval_id: String,
    served: bool,
}

pub(super) struct Session {
    pub id: String,
    client: DaemonClient,
    reader: tokio::task::JoinHandle<()>,
    tracker: TurnTracker,
    prompt_id: Option<Value>,
    permissions: HashMap<String, Pending>,
    calls: HashSet<String>,
    cancelled: bool,
    streamed: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Release the reader's connection too. The daemon now closes the
        // owned session, even on an abrupt editor disconnect.
        self.reader.abort();
    }
}

async fn request(client: &DaemonClient, req: ClientRequest) -> Result<Vec<ServerEvent>> {
    let reply = tokio::time::timeout(Duration::from_secs(30), client.request(req)).await??;
    for event in &reply {
        if let ServerEvent::Error { message, .. } = event {
            bail!("{message}");
        }
    }
    Ok(reply)
}

impl Session {
    pub async fn open(
        config: &AppConfig,
        paths: &DaemonPaths,
        cwd: &str,
        plugins: Vec<&Plugin>,
        feed: Feed,
    ) -> Result<Self> {
        crate::run::ensure_daemon(paths, &crate::run::daemon_launcher()).await?;
        let client = crate::run::connect_checked(&paths.socket_path, ClientKind::Headless).await?;
        let (provider, model) = crate::run::defaults(client.handshake(), config);
        ensure!(
            provider != "openai-chatgpt" || !crate::run::login_required(client.handshake()),
            "Sign in to ChatGPT through RustBucket's /providers first"
        );
        let opened = request(
            &client,
            ClientRequest::OpenSession {
                resume: None,
                provider,
                model,
                cwd: cwd.to_owned(),
                add_dirs: Vec::new(),
                plugin_dirs: plugins.iter().map(|p| p.dir()).collect(),
                trust_workspace: false,
                grants: Vec::new(),
                session_id: None,
                selection_override: None,
                self_dev: false,
                dangerous: false,
                unlock: false,
            },
        )
        .await?;
        let id = opened
            .iter()
            .find_map(|event| match event {
                ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            .ok_or_else(|| anyhow!("No session returned"))?;
        request(
            &client,
            ClientRequest::CloseSessionOnDisconnect {
                session_id: id.clone(),
            },
        )
        .await?;
        for plugin in plugins {
            plugin.check(&opened)?;
        }
        request(
            &client,
            ClientRequest::SetRunOptions {
                session_id: id.clone(),
                append_system_prompt: None,
                max_turns: None,
                on_ask: None,
                agent: None,
                permission_mode: None,
                child: false,
            },
        )
        .await?;
        let listen = client.clone();
        let sid = id.clone();
        let reader = tokio::spawn(async move {
            loop {
                let event = listen.next_message().await;
                let ended = event.is_none();
                if feed.send((sid.clone(), event)).await.is_err() || ended {
                    break;
                }
            }
        });
        let mut session = Self {
            tracker: TurnTracker::new(&id, OnAsk::Ask),
            id,
            client,
            reader,
            prompt_id: None,
            permissions: HashMap::new(),
            calls: HashSet::new(),
            cancelled: false,
            streamed: false,
        };
        for event in opened {
            if let ServerEvent::Question { .. } = event {
                session.handle(Some(Incoming::Server(event))).await?;
            }
        }
        Ok(session)
    }

    pub fn busy_with(&self, id: &Value) -> bool {
        self.prompt_id.as_ref() == Some(id)
    }

    pub async fn prompt(&mut self, id: &Value, content: String) -> Result<()> {
        if self.prompt_id.is_some() {
            return emit(error(
                id,
                -32600,
                "A prompt is already running in this session",
            ));
        }
        // Always a message. A client has no implicit access to slash
        // commands, path grants or project trust through the prompt.
        self.client
            .send(ClientRequest::SendMessage {
                session_id: self.id.clone(),
                content,
                mentions: Vec::new(),
                images: Vec::new(),
            })
            .await?;
        self.tracker.begin();
        self.cancelled = false;
        self.streamed = false;
        self.prompt_id = Some(id.clone());
        Ok(())
    }

    pub async fn close(&mut self) -> Result<()> {
        self.cancel().await?;
        request(
            &self.client,
            ClientRequest::CloseSession {
                session_id: self.id.clone(),
            },
        )
        .await?;
        if let Some(id) = self.prompt_id.take() {
            emit(response(&id, json!({"stopReason":"cancelled"})))?;
        }
        Ok(())
    }

    pub async fn cancel(&mut self) -> Result<()> {
        if self.prompt_id.is_none() || self.cancelled {
            return Ok(());
        }
        self.cancelled = true;
        self.dismiss_pending().await?;
        // A cancel immediately behind SendMessage can race admission. Wait
        // for the echo to know the turn is ours before targeting it.
        if !self.tracker.sent() {
            self.interrupt().await?;
        }
        Ok(())
    }

    async fn dismiss_pending(&mut self) -> Result<()> {
        // A concurrent MCP caller can still be awaiting an answer after
        // our prompt finishes. It must not hang or inherit the next turn.
        for (_, pending) in self.permissions.drain() {
            if pending.served {
                self.client
                    .send(standalone(
                        &self.id,
                        pending.approval_id,
                        ApprovalDecision::deny(),
                    ))
                    .await?;
            }
        }
        Ok(())
    }

    async fn interrupt(&mut self) -> Result<()> {
        let request = self
            .tracker
            .deny_open("Cancelled by the ACP client")
            .unwrap_or_else(|| ClientRequest::CancelTurn {
                session_id: self.id.clone(),
            });
        self.client.send(request).await
    }

    /// A reply is consumed at most once, and only by the session which
    /// emitted the request. A served child can ask beside a paused batch.
    pub async fn answer(&mut self, key: &str, value: &Value) -> Result<bool> {
        let Some(pending) = self.permissions.remove(key) else {
            return Ok(false);
        };
        self.decide(pending, decision(value)).await?;
        Ok(true)
    }

    async fn decide(&mut self, pending: Pending, decision: ApprovalDecision) -> Result<()> {
        if pending.served {
            return self
                .client
                .send(standalone(&self.id, pending.approval_id, decision))
                .await;
        }
        if let Some(request) = self
            .tracker
            .answer(Some(&pending.approval_id), decision)
            .map_err(anyhow::Error::msg)?
        {
            self.client.send(request).await?;
        }
        Ok(())
    }

    async fn ask(&mut self, item: &BatchApprovalItem, ours: bool) -> Result<()> {
        let pending = Pending {
            approval_id: item.approval_id.clone(),
            served: item.served,
        };
        // A plan card may switch the permission mode or replace the session.
        // Its choices cannot be translated into an ordinary allow-once.
        if !ours || self.cancelled || !item.choices.is_empty() {
            return self.decide(pending, ApprovalDecision::deny()).await;
        }
        let key = format!("permission:{}:{}", self.id, item.approval_id);
        if self.permissions.contains_key(&key) {
            return Ok(());
        }
        // An older daemon only provided a tool id with an edit preview.
        // Give the approval its own visible call in that case, never match
        // by command text or infer a grant from another identical call.
        let id = item
            .tool_use_id
            .as_deref()
            .or_else(|| item.preview.as_ref().map(|p| p.tool_use_id.as_str()))
            .unwrap_or(&key);
        self.tool(id, &item.tool_name, Some(&item.args))?;
        let mut detail = format!("{}\n{}", item.reason, item.args);
        if let Some(path) = &item.cwd {
            detail.push_str(&format!("\nWorking directory: {path}"));
        }
        if let Some(preview) = &item.preview
            && preview.args == item.args
            && preview.tool_use_id == id
        {
            detail.push('\n');
            detail.push_str(&preview.text);
        }
        emit(json!({
            "jsonrpc":"2.0","id":key,"method":"session/request_permission",
            "params":{"sessionId":self.id,"toolCall":{
                "toolCallId":id,"title":item.tool_name,"rawInput":item.args,
                "kind":tool_kind(&item.tool_name),"status":"pending",
                "content":[{"type":"content","content":{"type":"text","text":detail}}]
            },"options":[
                {"optionId":"reject","name":"Deny once","kind":"reject_once"},
                {"optionId":"allow","name":"Allow once","kind":"allow_once"}
            ]}
        }))?;
        self.permissions.insert(key, pending);
        Ok(())
    }

    /// False when the session is no longer usable.
    pub async fn handle(&mut self, incoming: Option<Incoming>) -> Result<bool> {
        match incoming {
            Some(Incoming::Session(event)) if event.session_id == self.id => {
                if matches!(
                    event.event,
                    Event::State {
                        state: SessionState::Closed
                    }
                ) {
                    return self.lost();
                }
                self.on_event(event).await?;
            }
            Some(Incoming::Server(ServerEvent::Question { question }))
                if question.session_id.as_deref() == Some(&self.id) =>
            {
                // No elicitation capability is advertised. Dismiss with the
                // same default as headless runs, including skip for trust.
                self.client
                    .send(ClientRequest::Answer {
                        id: question.id,
                        choice: question.default,
                        values: None,
                    })
                    .await?;
            }
            Some(Incoming::Server(ServerEvent::Error { message, .. })) => {
                self.cancel().await?;
                if let Some(id) = self.prompt_id.take() {
                    self.tracker.abandon();
                    self.calls.clear();
                    emit(error(&id, -32603, &message))?;
                }
            }
            None | Some(Incoming::Server(ServerEvent::Detached { .. })) => return self.lost(),
            _ => {}
        }
        Ok(true)
    }

    fn lost(&mut self) -> Result<bool> {
        if let Some(id) = self.prompt_id.take() {
            emit(error(&id, -32603, "RustBucket session closed"))?;
        }
        Ok(false)
    }

    async fn on_event(&mut self, mut event: SessionEvent) -> Result<()> {
        if let Event::ApprovalRequested { requests, .. } = &mut event.event {
            for item in requests.iter().filter(|a| a.served) {
                self.ask(item, self.prompt_id.is_some()).await?;
            }
            requests.retain(|item| !item.served);
            if requests.is_empty() {
                return Ok(());
            }
        }
        if let Event::ApprovalResolved { approval_ids } = &event.event {
            self.permissions
                .retain(|_, pending| !approval_ids.contains(&pending.approval_id));
        }
        let sent = self.tracker.sent();
        let ours = self.tracker.on_event(&event).ours;
        if sent && !self.tracker.sent() && self.cancelled {
            self.interrupt().await?;
        }
        if let Event::ApprovalRequested { requests, .. } = &event.event {
            for item in requests {
                self.ask(item, ours).await?;
            }
        }
        if !ours {
            return Ok(());
        }
        match event.event {
            Event::AssistantStart => self.streamed = false,
            Event::TextDelta { text } => {
                self.streamed |= !text.is_empty();
                self.text(&text)?;
            }
            Event::ToolUseStart { id, name } => self.tool(&id, &name, None)?,
            Event::AssistantMessage { message } => {
                for block in message.content {
                    match block {
                        ContentBlock::Text { text } if !self.streamed => self.text(&text)?,
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        } => self.tool(&id, &name, Some(&input))?,
                        _ => {}
                    }
                }
            }
            Event::ToolProgress {
                tool_use_id, chunk, ..
            } => {
                self.progress(&tool_use_id, "in_progress", &chunk)?;
            }
            Event::ToolResult { message, .. } => {
                for block in message.content {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        tool_name,
                        output,
                        is_error,
                        ..
                    } = block
                    {
                        if !self.calls.contains(&tool_use_id) {
                            self.tool(&tool_use_id, tool_name.as_deref().unwrap_or("tool"), None)?;
                        }
                        self.progress(
                            &tool_use_id,
                            if is_error { "failed" } else { "completed" },
                            &output,
                        )?;
                        self.calls.remove(&tool_use_id);
                    }
                }
            }
            Event::State {
                state: SessionState::Idle,
            } if self.tracker.ready => self.finish().await?,
            _ => {}
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        let Some(id) = self.prompt_id.take() else {
            return Ok(());
        };
        self.dismiss_pending().await?;
        for call in std::mem::take(&mut self.calls) {
            self.progress(&call, "failed", "No tool result")?;
        }
        let stop = match self.tracker.result.take() {
            _ if self.cancelled => "cancelled",
            Some(result) => match (result.subtype, result.failure_kind) {
                (ResultSubtype::Cancelled, _) => "cancelled",
                (ResultSubtype::Success, _) => "end_turn",
                (_, Some(FailureKind::MaxTurns)) => "max_turn_requests",
                (_, Some(FailureKind::ContextOverflow)) => "max_tokens",
                (_, kind) => {
                    return emit(error(
                        &id,
                        if kind == Some(FailureKind::AuthError) {
                            -32000
                        } else {
                            -32603
                        },
                        result.error.as_deref().unwrap_or("RustBucket turn failed"),
                    ));
                }
            },
            None => return emit(error(&id, -32603, "Turn ended without a result")),
        };
        emit(response(&id, json!({"stopReason":stop})))
    }

    fn update(&self, update: Value) -> Result<()> {
        emit(
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":self.id,"update":update}}),
        )
    }

    fn text(&self, text: &str) -> Result<()> {
        self.update(
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}),
        )
    }

    fn tool(&mut self, id: &str, name: &str, input: Option<&Value>) -> Result<()> {
        let first = self.calls.insert(id.to_owned());
        let mut update = json!({
            "sessionUpdate": if first {"tool_call"} else {"tool_call_update"},
            "toolCallId":id,"title":name,"status":"pending","kind":tool_kind(name)
        });
        if let Some(input) = input {
            update["rawInput"] = input.clone();
        }
        self.update(update)
    }

    fn progress(&self, id: &str, status: &str, text: &str) -> Result<()> {
        self.update(json!({
            "sessionUpdate":"tool_call_update","toolCallId":id,"status":status,
            "content":[{"type":"content","content":{"type":"text","text":text}}]
        }))
    }
}

fn tool_kind(name: &str) -> &'static str {
    match name {
        "shell" => "execute",
        "read_file" => "read",
        "edit_file" | "write_file" => "edit",
        "glob" | "grep" => "search",
        "web_fetch" => "fetch",
        _ => "other",
    }
}

fn standalone(session_id: &str, id: String, decision: ApprovalDecision) -> ClientRequest {
    ClientRequest::BatchApprovalResponse {
        session_id: session_id.to_owned(),
        decisions: HashMap::from([(id, decision)]),
    }
}

fn decision(value: &Value) -> ApprovalDecision {
    let outcome = &value["result"]["outcome"];
    if value.get("error").is_none()
        && outcome["outcome"] == "selected"
        && outcome["optionId"] == "allow"
    {
        ApprovalDecision::approve_once()
    } else {
        ApprovalDecision::deny()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_positive_response_grants_one_operation() {
        for reply in [
            json!({"result":{"outcome":{"outcome":"cancelled"}}}),
            json!({"result":{"outcome":{"outcome":"selected","optionId":"unknown"}}}),
            json!({"result":{"outcome":{"outcome":"selected","optionId":"reject"}}}),
            json!({"result":{"outcome":{"outcome":"selected","optionId":"allow"}},"error":{}}),
            json!({"error":{"code":-32601}}),
        ] {
            assert!(!decision(&reply).approved);
        }
        let yes = json!({"result":{"outcome":{"outcome":"selected","optionId":"allow"}}});
        assert_eq!(
            decision(&yes).scope,
            rb_schema::approval::ApprovalScope::Once
        );
        assert!(decision(&yes).approved);
    }
}
