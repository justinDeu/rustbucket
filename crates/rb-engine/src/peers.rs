//! Two-way consent for independent sessions sharing a daemon. Each owner
//! answers a separate question routed to their own session. Permissions are
//! tied to those two attachments, never inherited by children or saved.
//! Asking a peer never takes its turn lock or waits with the registry held.

use crate::Engine;
use crate::bus::SessionBus;
use crate::questions::{APPROVE, Ask, OnAnswer, REFUSE, WithdrawOnDrop};
use anyhow::{Result, anyhow, bail, ensure};
use rb_schema::question::{QuestionKind, QuestionOption};
use rb_schema::session::TitleSource;
use rb_tools::{
    Concurrency, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const ALLOWANCE: usize = 8;

type Pair = [String; 2];

fn pair(a: &str, b: &str) -> Pair {
    if a < b {
        [a.into(), b.into()]
    } else {
        [b.into(), a.into()]
    }
}

#[derive(Default)]
pub(crate) struct Peers(Mutex<BTreeMap<Pair, Consent>>);

struct Consent {
    owners: [u64; 2],
    state: State,
    // Keep the request private until the sender consents to sharing it.
    private_to: Option<String>,
    closed: CancellationToken,
}

enum State {
    Asking,
    Allowed(usize),
    Refused,
}

impl Drop for Consent {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

/// An unfinished or cancelled exchange must not leave an approval behind.
struct Pending<'a> {
    peers: &'a Peers,
    key: Pair,
    closed: CancellationToken,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut peers = self.peers.lock();
        if !self.closed.is_cancelled()
            && peers
                .get(&self.key)
                .is_some_and(|p| matches!(p.state, State::Asking))
        {
            peers.remove(&self.key);
        }
    }
}

impl Peers {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<Pair, Consent>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn forget(&self, session: &str) {
        self.lock()
            .retain(|pair, _| !pair.iter().any(|id| id == session));
    }

    pub(crate) fn detached(&self, session: &str, client: u64) {
        self.lock().retain(|pair, p| {
            !pair
                .iter()
                .zip(p.owners)
                .any(|(id, owner)| id == session && client == owner)
        });
    }

    /// Only fresh input from a person renews the exchange. Wakes, retries
    /// and other agent messages cannot keep each other running forever.
    pub(crate) fn user_input(&self, session: &str) {
        self.lock().retain(|pair, p| {
            if pair.iter().any(|id| id == session) {
                match &mut p.state {
                    State::Allowed(left) => *left = ALLOWANCE,
                    State::Refused => return false,
                    State::Asking => {}
                }
            }
            true
        });
    }

    pub(crate) fn command(&self, session: &str, args: &str) -> Result<String> {
        let mut peers = self.lock();
        let others = |pair: &Pair| pair.iter().any(|id| id == session);
        if args.is_empty() || args == "list" {
            let mut lines = vec![format!("This session  {session}")];
            for (key, grant) in peers.iter().filter(|(k, _)| others(k)) {
                if grant.private_to.as_deref().is_some_and(|id| id != session) {
                    continue;
                }
                let other = if key[0] == session { &key[1] } else { &key[0] };
                let state = match grant.state {
                    State::Allowed(n) => format!("approved · {n} messages left"),
                    State::Asking => "awaiting approval".into(),
                    State::Refused => "declined".into(),
                };
                lines.push(format!("{other}  {state}"));
            }
            if lines.len() == 1 {
                lines.push("No peers. The first agent_send asks both users.".into());
            }
            return Ok(lines.join("\n"));
        }
        let Some(id) = args.strip_prefix("revoke ").map(str::trim) else {
            bail!("Use /peers list or /peers revoke <session-id|all>");
        };
        if id == "all" {
            peers.retain(|k, _| !others(k));
        } else {
            ensure!(
                peers.remove(&pair(session, id)).is_some(),
                "No such peer for this session."
            );
        }
        Ok("Revoked messaging permission.".into())
    }

    /// Recheck under mailbox admission, after the action-id retry check.
    pub(crate) fn admit(&self, sender: &str, target: &str, ticket: &Ticket) -> Result<()> {
        let mut peers = self.lock();
        let Some(grant) = peers.get_mut(&pair(sender, target)) else {
            bail!("Peer permission expired.")
        };
        ensure!(
            !ticket.closed.is_cancelled() && ticket.current(),
            "Peer ownership changed."
        );
        let State::Allowed(left) = &mut grant.state else {
            bail!("Peer permission required.")
        };
        ensure!(
            *left > 0,
            "Peer message limit reached. Wait for user input in either session."
        );
        *left -= 1;
        Ok(())
    }
}

pub(crate) struct Ticket {
    buses: [Arc<SessionBus>; 2],
    owners: [u64; 2],
    closed: CancellationToken,
}

impl Ticket {
    fn current(&self) -> bool {
        self.buses
            .iter()
            .zip(self.owners)
            .all(|(bus, owner)| bus.is_input_owner(owner))
    }
}

fn interactive_owner(bus: &SessionBus) -> Option<u64> {
    if bus.is_child() {
        return None;
    }
    bus.client_infos()
        .into_iter()
        .find(|client| client.owns_input && client.kind.is_interactive())
        .map(|client| client.id)
}

impl Engine {
    fn peer_title(&self, session: &str) -> Option<String> {
        self.store
            .cached_entry(session)?
            .title
            .as_ref()
            .filter(|title| title.source == TitleSource::User)
            .map(|title| title.text.clone())
    }

    async fn peer_bus(&self, id: &str) -> Result<(Arc<SessionBus>, u64)> {
        let unavailable =
            || anyhow!("Peer messaging needs two live top-level sessions with interactive owners.");
        let bus = self.get_bus(id).await.ok_or_else(unavailable)?;
        if self.spawns.is_child_session(id) || self.sessions.is_closing(id) {
            return Err(unavailable());
        }
        let owner = interactive_owner(&bus).ok_or_else(unavailable)?;
        Ok((bus, owner))
    }

    pub(crate) async fn peer_ticket(
        &self,
        sender: &str,
        target: &str,
        message: &str,
    ) -> Result<Ticket> {
        ensure!(sender != target, "A session cannot message itself.");
        let key = pair(sender, target);
        let (a, first) = self.peer_bus(&key[0]).await?;
        let (b, second) = self.peer_bus(&key[1]).await?;
        let owners = [first, second];
        let mut ticket = Ticket {
            buses: [a, b],
            owners,
            closed: CancellationToken::new(),
        };
        {
            let mut peers = self.peers.lock();
            if let Some(grant) = peers.get(&key).filter(|g| g.owners == owners) {
                match grant.state {
                    State::Allowed(_) => {
                        ticket.closed = grant.closed.clone();
                        return Ok(ticket);
                    }
                    State::Refused => {
                        bail!("Peer messaging was declined. Wait for new user input.")
                    }
                    State::Asking => bail!("Both sessions are already being asked. Retry later."),
                }
            }
            peers.insert(
                key.clone(),
                Consent {
                    owners,
                    state: State::Asking,
                    private_to: Some(sender.to_owned()),
                    closed: ticket.closed.clone(),
                },
            );
        }
        let pending = Pending {
            peers: &self.peers,
            key,
            closed: ticket.closed.clone(),
        };
        for (id, other, outgoing) in [(sender, target, true), (target, sender, false)] {
            ensure!(
                ticket.current() && !ticket.closed.is_cancelled(),
                "Peer permission expired."
            );
            let approved = tokio::select! {
                biased;
                () = ticket.closed.cancelled() => bail!("Peer request withdrawn."),
                answer = self.ask_peer(id, other, outgoing, message) => answer,
            };
            let mut peers = self.peers.lock();
            ensure!(!ticket.closed.is_cancelled(), "Peer request withdrawn.");
            let grant = peers
                .get_mut(&pending.key)
                .ok_or_else(|| anyhow!("Peer permission revoked."))?;
            if !approved {
                grant.state = State::Refused;
                bail!("Peer messaging was not approved. No message sent.");
            }
            grant.private_to = None;
            if !outgoing {
                ensure!(ticket.current(), "Peer ownership changed.");
                grant.state = State::Allowed(ALLOWANCE);
            }
        }
        Ok(ticket)
    }

    async fn ask_peer(&self, id: &str, other: &str, outgoing: bool, message: &str) -> bool {
        let title = if outgoing {
            "Allow this agent to message another session?"
        } else {
            "Allow another session to message this agent?"
        };
        let name = self
            .peer_title(other)
            .unwrap_or_else(|| "Untitled session".into());
        // Display the message as literal text even when it contains Markdown.
        let preview = message
            .lines()
            .map(|line| format!("    {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let body = format!(
            "Other session `{other}`\n\n    {}\n\n\
             Both users must agree. Either agent may then send messages and wake the other. \
             Tool permissions stay separate. Up to {ALLOWANCE} messages between user inputs. \
             Revoke with `/peers revoke {other}`.\n\nFirst message\n\n{preview}",
            name.replace(['\n', '\r'], " ")
        );
        let Ok(question) = self.questions.ask(Ask {
            session_id: id.into(),
            kind: QuestionKind::Plugin,
            title: title.into(),
            body,
            source: Some("agent_send".into()),
            options: vec![
                QuestionOption::new(APPROVE, "Allow two-way messaging until disconnect"),
                QuestionOption::new(REFUSE, "Decline"),
            ],
            default: REFUSE.into(),
            fields: vec![],
            items: vec![],
            url: None,
            key: None,
            needs_client: true,
            on_answer: OnAnswer::Reply(tx),
        }) else {
            return false;
        };
        let _guard = WithdrawOnDrop {
            questions: self.questions.clone(),
            id: Some(question.id),
        };
        matches!(tokio::time::timeout(Duration::from_secs(300), rx).await, Ok(Ok(answer)) if answer.choice == APPROVE)
    }

    /// Never expose first prompts, automatic summaries or transcripts.
    /// Other worktrees can be addressed by an explicit id from /peers.
    async fn peer_sessions(&self, sender: &str) -> Result<serde_json::Value> {
        self.peer_bus(sender).await?;
        let cwd = self
            .get_runtime(sender)
            .await
            .and_then(|runtime| runtime.working_dir.clone())
            .ok_or_else(|| anyhow!("Session has no working directory."))?;
        let candidates: Vec<_> = self
            .sessions
            .buses()
            .await
            .iter()
            .filter(|(id, _)| *id != sender)
            .map(|(id, bus)| (id.clone(), bus.clone()))
            .collect();
        let mut sessions = BTreeMap::new();
        for (id, bus) in candidates {
            if interactive_owner(&bus).is_none() || self.sessions.is_closing(&id) {
                continue;
            }
            let approved = self
                .peers
                .lock()
                .get(&pair(sender, &id))
                .is_some_and(|p| matches!(p.state, State::Allowed(_)));
            if let Some(runtime) = self.get_runtime(&id).await
                && (approved || runtime.working_dir.as_ref() == Some(&cwd))
                && !self.spawns.is_child_session(&id)
            {
                sessions.insert(id.clone(), serde_json::json!({"session_id":id, "title":self.peer_title(&id), "approved":approved}));
            }
        }
        Ok(
            serde_json::json!({"session_id":sender,"sessions":sessions.into_values().collect::<Vec<_>>()}),
        )
    }
}

struct SessionsTool {
    engine: Arc<Engine>,
    descriptor: ToolDescriptor,
}

pub(crate) fn sessions_tool(engine: &Arc<Engine>) -> Arc<dyn Tool> {
    Arc::new(SessionsTool {
        engine: engine.clone(),
        descriptor: ToolDescriptor {
            name: "agent_sessions".into(),
            description: "List other interactive sessions in this directory and approved peers, by id and user-assigned name. Use for user-requested coordination with agent_send.".into(),
            input_schema: serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
            category: ToolCategory::Read,
            permission: ToolPermissionSpec { category: ToolCategory::Read, params: vec![] },
            concurrency: Concurrency::Shared,
        },
    })
}

#[async_trait::async_trait]
impl Tool for SessionsTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }
    async fn run(&self, _: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        match self.engine.peer_sessions(&ctx.session_id).await {
            Ok(value) => ToolOutput::ok(value.to_string()),
            Err(e) => ToolOutput::error(e.to_string()),
        }
    }
}
