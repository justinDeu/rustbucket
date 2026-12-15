//! Runtime teams: the store of teams a lead created, their mailboxes, and
//! the team requests the daemon serves.

pub mod mailbox;
pub mod store;

pub use mailbox::{
    TeamMailboxes, TeamMessage, TeamMessageKind, TeamMessageRef, TeamRecipient, TeamSender,
};
pub use store::{RuntimeTeam, RuntimeTeamMember, TeamMemberStatus, TeamStore};

use super::*;
use futures_util::{StreamExt, stream};
use rb_agent::agents::FailurePolicy;
use rb_schema::agent_message::{AgentMessageDelivery, AgentMessageTarget, AgentSend};

struct TeamAssignmentGuard {
    runtime: Arc<crate::registry::TeamRuntime>,
    team_id: String,
    member: String,
    armed: bool,
}

impl Drop for TeamAssignmentGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let runtime = self.runtime.clone();
        let team_id = self.team_id.clone();
        let member = self.member.clone();
        tokio::spawn(async move {
            let _ = runtime
                .teams
                .write()
                .await
                .mark_completed(&team_id, &member, false);
        });
    }
}

fn status_label(status: TeamMemberStatus) -> String {
    match status {
        TeamMemberStatus::Idle => "idle",
        TeamMemberStatus::Assigned => "assigned",
        TeamMemberStatus::Running => "running",
        TeamMemberStatus::Completed => "completed",
        TeamMemberStatus::Dropped => "dropped",
        TeamMemberStatus::Failed => "failed",
    }
    .to_string()
}

fn team_member_infos(team: &RuntimeTeam) -> Vec<rb_ipc::RuntimeTeamMemberInfo> {
    team.members
        .values()
        .map(|m| rb_ipc::RuntimeTeamMemberInfo {
            name: m.name.clone(),
            agent: m.agent.clone(),
            status: status_label(m.status),
        })
        .collect()
}

fn recipient_from_spec(spec: rb_ipc::TeamMessageRecipient) -> TeamRecipient {
    use rb_ipc::TeamMessageRecipient;
    match spec {
        TeamMessageRecipient::Lead => TeamRecipient::Lead,
        TeamMessageRecipient::Member { name } => TeamRecipient::Member { name },
        TeamMessageRecipient::Role { name } => TeamRecipient::Role { name },
        TeamMessageRecipient::Broadcast => TeamRecipient::Broadcast,
    }
}

fn recipient_to_spec(r: &TeamRecipient) -> rb_ipc::TeamMessageRecipient {
    use rb_ipc::TeamMessageRecipient;
    match r {
        TeamRecipient::Lead => TeamMessageRecipient::Lead,
        TeamRecipient::Member { name } => TeamMessageRecipient::Member { name: name.clone() },
        TeamRecipient::Role { name } => TeamMessageRecipient::Role { name: name.clone() },
        TeamRecipient::Broadcast => TeamMessageRecipient::Broadcast,
    }
}

fn kind_from_spec(spec: rb_ipc::TeamMessageKindSpec) -> TeamMessageKind {
    use rb_ipc::TeamMessageKindSpec as S;
    match spec {
        S::Finding => TeamMessageKind::Finding,
        S::Blocker => TeamMessageKind::Blocker,
        S::Request => TeamMessageKind::Request,
        S::Decision => TeamMessageKind::Decision,
        S::Handoff => TeamMessageKind::Handoff,
        S::Status => TeamMessageKind::Status,
    }
}

fn kind_to_spec(k: TeamMessageKind) -> rb_ipc::TeamMessageKindSpec {
    use rb_ipc::TeamMessageKindSpec as S;
    match k {
        TeamMessageKind::Finding => S::Finding,
        TeamMessageKind::Blocker => S::Blocker,
        TeamMessageKind::Request => S::Request,
        TeamMessageKind::Decision => S::Decision,
        TeamMessageKind::Handoff => S::Handoff,
        TeamMessageKind::Status => S::Status,
    }
}

impl Engine {
    pub async fn list_teams(&self, session_id: Option<&str>) -> Vec<rb_ipc::RuntimeTeamInfo> {
        let store = self.team_runtime.teams.read().await;
        let teams: Vec<RuntimeTeam> = match session_id {
            Some(sid) => store.list_for_session(sid),
            None => store.list_all(),
        };
        teams
            .into_iter()
            .map(|t| rb_ipc::RuntimeTeamInfo {
                id: t.id,
                name: t.name,
                session_id: t.session_id,
                lead: t.lead,
                member_count: t.members.len(),
            })
            .collect()
    }

    /// Create a runtime team from a registered template. If `task` is
    /// Some, also assigns it to every non-dropped member, spawning one
    /// child session per member (parallel because spawn_child is
    /// independent across sessions).
    pub async fn create_team_from_template(
        self: Arc<Self>,
        session_id: String,
        template: String,
        name_override: Option<String>,
        task: Option<String>,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let runtime = self
            .get_runtime(&session_id)
            .await
            .ok_or_else(|| anyhow!("session {session_id} has no permission runtime"))?;
        let template_def = {
            let reg = runtime.host.agents_registry();
            let locked = reg
                .lock()
                .map_err(|e| anyhow!("agents registry mutex poisoned: {e}"))?;
            locked
                .get_team_template(&template)
                .cloned()
                .ok_or_else(|| anyhow!("unknown team template: {template}"))?
        };

        let team_id = uuid::Uuid::new_v4().to_string();
        let team_name = name_override.unwrap_or_else(|| template_def.name.clone());

        // Expand template members. For each (agent, count), produce
        // `count` runtime members named "<agent>-1", "<agent>-2"... if
        // the template didn't supply an explicit name.
        let mut runtime_members: std::collections::BTreeMap<String, RuntimeTeamMember> =
            std::collections::BTreeMap::new();
        for member in &template_def.members {
            for i in 0..member.count {
                let name = match (&member.name, member.count) {
                    (Some(n), 1) => n.clone(),
                    (Some(n), _) => format!("{n}-{}", i + 1),
                    (None, 1) => member.agent.clone(),
                    (None, _) => format!("{}-{}", member.agent, i + 1),
                };
                runtime_members.insert(
                    name.clone(),
                    RuntimeTeamMember {
                        name,
                        agent: member.agent.clone(),
                        status: TeamMemberStatus::Idle,
                    },
                );
            }
        }

        let team = RuntimeTeam {
            id: team_id.clone(),
            name: team_name.clone(),
            session_id: session_id.clone(),
            lead: template_def.lead.clone(),
            members: runtime_members,
            policy: template_def.policy.clone(),
        };

        let member_infos = team_member_infos(&team);
        let policy = team.policy.clone();
        self.team_runtime.teams.write().await.create(team)?;

        // Build the events list. The first is always TeamCreated. If
        // task is Some, we also spawn each member; their assigned events
        // get appended.
        let mut events = vec![ServerEvent::TeamCreated {
            team_id: team_id.clone(),
            name: team_name.clone(),
            members: member_infos.clone(),
        }];

        if let Some(task) = task {
            let names: Vec<String> = member_infos.iter().map(|m| m.name.clone()).collect();
            let concurrency = policy.concurrency.max(1);
            let failure = policy.failure;
            let cancelled = CancellationToken::new();
            let assignments = stream::iter(names.into_iter().map(|member_name| {
                let engine = self.clone();
                let team_id = team_id.clone();
                let task = task.clone();
                let session_id = session_id.clone();
                let cancel = cancelled.child_token();
                async move {
                    if cancel.is_cancelled() {
                        return (
                            member_name,
                            Err(anyhow!("cancelled by team fail-fast policy")),
                        );
                    }
                    let result = engine
                        .assign_team_member_inner(&team_id, &member_name, task, &session_id, cancel)
                        .await;
                    (member_name, result)
                }
            }))
            .buffer_unordered(concurrency);
            tokio::pin!(assignments);
            while let Some((member_name, result)) = assignments.next().await {
                match result {
                    Ok(child_session_id) => events.push(ServerEvent::TeamMemberAssigned {
                        team_id: team_id.clone(),
                        member: member_name,
                        child_session_id,
                    }),
                    Err(e) => {
                        if failure == FailurePolicy::FailFast {
                            cancelled.cancel();
                        }
                        events.push(ServerEvent::Error {
                            message: format!("assign {member_name} failed: {e}"),
                            code: None,
                        });
                    }
                }
            }
        }

        Ok(events)
    }

    pub async fn add_team_member(
        &self,
        team_id: String,
        member: rb_ipc::TeamMemberSpec,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let runtime_member = RuntimeTeamMember {
            name: member.name.clone().unwrap_or_else(|| member.agent.clone()),
            agent: member.agent.clone(),
            status: TeamMemberStatus::Idle,
        };
        let info = rb_ipc::RuntimeTeamMemberInfo {
            name: runtime_member.name.clone(),
            agent: runtime_member.agent.clone(),
            status: status_label(runtime_member.status),
        };
        self.team_runtime
            .teams
            .write()
            .await
            .add_member(&team_id, runtime_member)?;
        Ok(vec![ServerEvent::TeamMemberAdded {
            team_id,
            member: info,
        }])
    }

    pub async fn drop_team_member(
        &self,
        team_id: String,
        member: String,
        _preserve_context: bool,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        self.team_runtime
            .teams
            .write()
            .await
            .drop_member(&team_id, &member)?;
        Ok(vec![ServerEvent::TeamMemberDropped { team_id, member }])
    }

    /// Public assign that the IPC handler calls. Resolves the team's
    /// parent session and forwards to `assign_team_member_inner`.
    pub async fn assign_team_member(
        self: Arc<Self>,
        team_id: String,
        member: String,
        task: String,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let parent_session_id = {
            let store = self.team_runtime.teams.read().await;
            store
                .get(&team_id)
                .map(|t| t.session_id.clone())
                .ok_or_else(|| anyhow!("team {team_id} not found"))?
        };
        let child_session_id = self
            .clone()
            .assign_team_member_inner(
                &team_id,
                &member,
                task,
                &parent_session_id,
                CancellationToken::new(),
            )
            .await?;
        Ok(vec![ServerEvent::TeamMemberAssigned {
            team_id,
            member,
            child_session_id,
        }])
    }

    /// Inner assign that returns the child session id without wrapping
    /// in a Vec<ServerEvent>. Used both by the public assign IPC entry
    /// point and by `create_team_from_template` when fanning out at
    /// creation time.
    async fn assign_team_member_inner(
        self: Arc<Self>,
        team_id: &str,
        member_name: &str,
        task: String,
        parent_session_id: &str,
        cancel: CancellationToken,
    ) -> Result<String> {
        // Resolve which agent this member runs.
        let agent_name = {
            let store = self.team_runtime.teams.read().await;
            let team = store
                .get(team_id)
                .ok_or_else(|| anyhow!("team {team_id} not found"))?;
            let m = team
                .members
                .get(member_name)
                .ok_or_else(|| anyhow!("member {member_name} not found in team {team_id}"))?;
            if m.status == TeamMemberStatus::Dropped {
                return Err(anyhow!("member {member_name} in team {team_id} is dropped"));
            }
            m.agent.clone()
        };

        // The Lua host's workspace snapshot is refreshed whenever roots change
        // and remains readable while the active turn owns the session record.
        let runtime = self.get_runtime(parent_session_id).await.ok_or_else(|| {
            anyhow!("parent session {parent_session_id} has no permission runtime")
        })?;
        let dirs = runtime.host.session_dirs(parent_session_id);
        let cached_cwd = runtime
            .working_dir
            .as_deref()
            .map(std::path::PathBuf::from)
            .or_else(|| dirs.first().map(|dir| dir.path.clone()));
        let record_snapshot = if cached_cwd.is_none() || dirs.is_empty() {
            self.get_session(parent_session_id)
                .await
                .and_then(|session| {
                    session.try_lock().ok().map(|record| {
                        (
                            record.working_dir.as_deref().map(std::path::PathBuf::from),
                            record.workspace_roots.clone(),
                        )
                    })
                })
        } else {
            None
        };
        let parent_cwd = cached_cwd
            .or_else(|| record_snapshot.as_ref().and_then(|(cwd, _)| cwd.clone()))
            .ok_or_else(|| {
                anyhow!("parent session {parent_session_id} has no workspace authority")
            })?;
        let workspace_roots = if dirs.is_empty() {
            record_snapshot.map_or_else(Vec::new, |(_, roots)| roots)
        } else {
            dirs.into_iter()
                .filter(|dir| dir.path != parent_cwd)
                .map(|dir| rb_schema::session::WorkspaceRoot {
                    path: dir.path.to_string_lossy().into_owned(),
                    access: if dir.writable {
                        rb_schema::session::RootAccess::ReadWrite
                    } else {
                        rb_schema::session::RootAccess::Read
                    },
                })
                .collect()
        };

        let request = SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: parent_session_id.to_string(),
            agent: agent_name.clone(),
            task,
            title: None,
            cwd: parent_cwd,
            mode_override: None,
            provider_override: None,
            model_override: None,
            effort: None,
            // Team members are long-running and the user is expected
            // to watch them — open a tmux pane.
            surface: rb_agent::agents::SpawnSurface::Pane,
            workspace_roots,
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        };
        let parent = self.top_level_spawn_context(parent_session_id).await?;

        // Only expose Running after every fallible lookup needed to attempt the
        // spawn has succeeded. From here on, all outcomes are finalized below.
        let (plan, backend) = self.prepare_spawn(&parent, &request, None).await?;
        let child_session_id = plan.child_session_id.clone();
        {
            let mut teams = self.team_runtime.teams.write().await;
            teams.assign_member(team_id, member_name)?;
            teams.mark_running(team_id, member_name, child_session_id.clone())?;
        }
        let mut assignment = TeamAssignmentGuard {
            runtime: self.team_runtime.clone(),
            team_id: team_id.to_owned(),
            member: member_name.to_owned(),
            armed: true,
        };
        let outcome = self
            .clone()
            .run_child(plan, backend, None, cancel, false)
            .await;

        let success = !outcome.is_error();
        let _ = self
            .team_runtime
            .teams
            .write()
            .await
            .mark_completed(team_id, member_name, success);
        assignment.armed = false;

        if success {
            Ok(child_session_id)
        } else {
            Err(anyhow!(
                "team member {member_name} failed: {}",
                outcome.output
            ))
        }
    }

    pub async fn send_team_message(
        self: &Arc<Self>,
        team_id: String,
        to_spec: rb_ipc::TeamMessageRecipient,
        kind_spec: rb_ipc::TeamMessageKindSpec,
        body: String,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let to = recipient_from_spec(to_spec);
        let kind = kind_from_spec(kind_spec);
        let id = uuid::Uuid::new_v4().to_string();
        let created_at = rb_agent::session::now_unix();
        let message = TeamMessage {
            id: id.clone(),
            team_id: team_id.clone(),
            from: TeamSender::System,
            to: to.clone(),
            kind,
            body: body.clone(),
            refs: vec![],
            created_at,
            requires_ack: false,
        };

        // Deliver under the team store snapshot.
        let recipients = {
            let teams = self.team_runtime.teams.read().await;
            self.team_runtime
                .mailboxes
                .write()
                .await
                .deliver(&teams, message.clone())?
        };

        // A targeted message that resolves to nobody (the lead was dropped, a
        // named member is no longer active, no member fills the role, or the
        // team has no other members) is otherwise a silent no-op: delivery
        // succeeds with an empty recipient set. Surface it to the user as an
        // Info notice rather than relying on a daemon log line they never see.
        let undelivered = recipients.is_empty().then(|| match &to {
            TeamRecipient::Lead => format!(
                "Team '{team_id}' message not delivered: the team has no active lead \
                 (it may have been dropped)."
            ),
            TeamRecipient::Member { name } => {
                format!("Team '{team_id}' message not delivered: '{name}' is not an active member.")
            }
            TeamRecipient::Role { name } => format!(
                "Team '{team_id}' message not delivered: no active member fills the '{name}' role."
            ),
            TeamRecipient::Broadcast => format!(
                "Team '{team_id}' message reached no recipients: the team has no other \
                 active members."
            ),
        });

        let (owner_session_id, live_recipients, inactive_recipients) = {
            let teams = self.team_runtime.teams.read().await;
            let owner = teams
                .get(&team_id)
                .map(|team| team.session_id.clone())
                .ok_or_else(|| anyhow!("team {team_id} not found"))?;
            let mut live = Vec::new();
            let mut inactive = Vec::new();
            for member in &recipients {
                match teams.active_child(&team_id, member) {
                    Some(run_id) => live.push((member.clone(), run_id.to_owned())),
                    None => inactive.push(member.clone()),
                }
            }
            (owner, live, inactive)
        };
        let mut delivery_notices = inactive_recipients
            .into_iter()
            .map(|member| {
                format!(
                    "Team message was stored for {member}, but that member has no live agent run."
                )
            })
            .collect::<Vec<_>>();
        for (index, (member, run_id)) in live_recipients.into_iter().enumerate() {
            let request = AgentSend {
                action_id: format!("team.{id}.{index}"),
                target: AgentMessageTarget::Run { run_id },
                message: format!("Team {kind:?} for {member}: {body}"),
                delivery: AgentMessageDelivery::Steer,
            };
            match self.agent_send(&owner_session_id, request).await {
                Ok(receipt) => delivery_notices.push(format!(
                    "Team message queued for {member} (receipt {}, status {:?}).",
                    receipt.action_id, receipt.status
                )),
                Err(error) => delivery_notices.push(format!(
                    "Team message was stored but not delivered to {member}: {error}"
                )),
            }
        }

        let view = rb_ipc::TeamMessageView {
            id,
            team_id,
            from: "system".to_string(),
            to: recipient_to_spec(&to),
            kind: kind_to_spec(kind),
            body,
            created_at,
        };
        let mut events = vec![ServerEvent::TeamMessageAdded { message: view }];
        if let Some(message) = undelivered {
            events.push(ServerEvent::Info { message });
        }
        events.extend(
            delivery_notices
                .into_iter()
                .map(|message| ServerEvent::Info { message }),
        );
        Ok(events)
    }
}
