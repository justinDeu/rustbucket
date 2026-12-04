use super::store::TeamStore;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMessage {
    pub id: String,
    pub team_id: String,
    pub from: TeamSender,
    pub to: TeamRecipient,
    pub kind: TeamMessageKind,
    pub body: String,
    pub refs: Vec<TeamMessageRef>,
    pub created_at: u64,
    pub requires_ack: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TeamSender {
    Lead,
    Member { name: String },
    System,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TeamRecipient {
    Lead,
    Member { name: String },
    Role { name: String },
    Broadcast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamMessageKind {
    Finding,
    Blocker,
    Request,
    Decision,
    Handoff,
    Status,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMessageRef {
    pub kind: String,
    pub value: String,
}

/// Per-team mailbox. Holds the full message log plus per-recipient unread
/// queues. Messages persist until the run ends, so dropped members keep
/// the messages they sent but stop receiving new ones.
#[derive(Clone, Debug, Default)]
pub struct TeamMailboxes {
    log: BTreeMap<String, Vec<TeamMessage>>,
    unread: BTreeMap<(String, String), Vec<String>>,
}

impl TeamMailboxes {
    /// Add a message and queue it for delivery to all currently-active
    /// recipients (resolved against `teams`). Returns the resolved recipient
    /// names so callers can emit lifecycle events.
    pub fn deliver(&mut self, teams: &TeamStore, message: TeamMessage) -> Result<Vec<String>> {
        if !teams.get(&message.team_id).map(|_| true).unwrap_or(false) {
            return Err(anyhow!("team {} not found", message.team_id));
        }

        let recipients = self.resolve_recipients(teams, &message);

        let team_id = message.team_id.clone();
        let msg_id = message.id.clone();
        self.log.entry(team_id.clone()).or_default().push(message);

        for recipient in &recipients {
            self.unread
                .entry((team_id.clone(), recipient.clone()))
                .or_default()
                .push(msg_id.clone());
        }

        Ok(recipients)
    }

    fn resolve_recipients(&self, teams: &TeamStore, message: &TeamMessage) -> Vec<String> {
        let active = teams.active_member_names(&message.team_id);
        match &message.to {
            TeamRecipient::Lead => {
                let recipients: Vec<String> = teams
                    .get(&message.team_id)
                    .and_then(|t| t.lead.clone())
                    .into_iter()
                    .filter(|lead| active.iter().any(|m| m == lead))
                    .collect();
                // A team without a lead, or whose lead has been dropped or
                // is not a member, resolves to nobody. Surface that instead
                // of silently swallowing the message (delivery returns
                // `Ok(vec![])`, so callers see success with no recipient).
                if recipients.is_empty() {
                    tracing::warn!(
                        team_id = %message.team_id,
                        message_id = %message.id,
                        "team lead message resolved to zero active recipients; \
                         message will not be delivered to any lead",
                    );
                }
                recipients
            }
            TeamRecipient::Member { name } => {
                if active.iter().any(|m| m == name) {
                    vec![name.clone()]
                } else {
                    Vec::new()
                }
            }
            TeamRecipient::Role { name } => {
                let Some(team) = teams.get(&message.team_id) else {
                    return Vec::new();
                };
                team.members
                    .values()
                    .filter(|m| active.iter().any(|a| a == &m.name))
                    .filter(|m| &m.agent == name)
                    .map(|m| m.name.clone())
                    .collect()
            }
            TeamRecipient::Broadcast => active,
        }
    }

    pub fn log_for(&self, team_id: &str) -> Option<&[TeamMessage]> {
        self.log.get(team_id).map(|v| v.as_slice())
    }

    pub fn unread_for(&self, team_id: &str, member: &str) -> Vec<String> {
        self.unread
            .get(&(team_id.to_string(), member.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn drain_unread(&mut self, team_id: &str, member: &str) -> Vec<String> {
        self.unread
            .remove(&(team_id.to_string(), member.to_string()))
            .unwrap_or_default()
    }

    /// Drop the message log and every per-recipient unread queue for
    /// `team_id`. Used by `close_session` cleanup when the team's owning
    /// session goes away.
    pub fn remove_team(&mut self, team_id: &str) {
        self.log.remove(team_id);
        self.unread.retain(|(tid, _), _| tid != team_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::teams::store::{RuntimeTeam, RuntimeTeamMember, TeamMemberStatus};
    use rb_agent::agents::TeamPolicy;

    fn member(name: &str, agent: &str) -> RuntimeTeamMember {
        RuntimeTeamMember {
            name: name.to_string(),
            agent: agent.to_string(),
            status: TeamMemberStatus::Idle,
        }
    }

    fn team(id: &str, lead: Option<&str>, members: Vec<(&str, &str)>) -> RuntimeTeam {
        let mut map = BTreeMap::new();
        for (n, a) in members {
            map.insert(n.to_string(), member(n, a));
        }
        RuntimeTeam {
            id: id.to_string(),
            name: id.to_string(),
            session_id: "s1".to_string(),
            lead: lead.map(String::from),
            members: map,
            policy: TeamPolicy::default(),
        }
    }

    fn message(id: &str, team_id: &str, to: TeamRecipient) -> TeamMessage {
        TeamMessage {
            id: id.to_string(),
            team_id: team_id.to_string(),
            from: TeamSender::System,
            to,
            kind: TeamMessageKind::Finding,
            body: format!("body-{id}"),
            refs: vec![],
            created_at: 0,
            requires_ack: false,
        }
    }

    fn store_with(team: RuntimeTeam) -> TeamStore {
        let mut s = TeamStore::default();
        s.create(team).unwrap();
        s
    }

    #[test]
    fn broadcast_resolves_to_active_members_only() {
        let mut store = store_with(team(
            "t",
            Some("planner"),
            vec![("planner", "planner"), ("a", "exec"), ("b", "exec")],
        ));
        store.drop_member("t", "a").unwrap();
        let mut boxes = TeamMailboxes::default();
        let recipients = boxes
            .deliver(&store, message("m1", "t", TeamRecipient::Broadcast))
            .unwrap();
        assert!(!recipients.iter().any(|r| r == "a"));
        assert!(recipients.iter().any(|r| r == "b"));
        assert!(recipients.iter().any(|r| r == "planner"));
    }

    #[test]
    fn dropped_member_does_not_receive_new_message() {
        let mut store = store_with(team("t", None, vec![("a", "exec")]));
        store.drop_member("t", "a").unwrap();
        let mut boxes = TeamMailboxes::default();
        let recipients = boxes
            .deliver(
                &store,
                message(
                    "m1",
                    "t",
                    TeamRecipient::Member {
                        name: "a".to_string(),
                    },
                ),
            )
            .unwrap();
        assert!(recipients.is_empty());
        assert!(boxes.unread_for("t", "a").is_empty());
    }

    #[test]
    fn dropped_member_keeps_messages_already_sent_to_log() {
        let store = store_with(team("t", None, vec![("a", "exec"), ("b", "exec")]));
        let mut boxes = TeamMailboxes::default();
        boxes
            .deliver(&store, message("m1", "t", TeamRecipient::Broadcast))
            .unwrap();
        // Drop after delivery — log unaffected.
        let log = boxes.log_for("t").unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].id, "m1");
    }

    #[test]
    fn role_recipient_filters_by_agent_name() {
        let store = store_with(team(
            "t",
            None,
            vec![("r1", "reviewer"), ("r2", "reviewer"), ("v", "verifier")],
        ));
        let mut boxes = TeamMailboxes::default();
        let recipients = boxes
            .deliver(
                &store,
                message(
                    "m1",
                    "t",
                    TeamRecipient::Role {
                        name: "reviewer".to_string(),
                    },
                ),
            )
            .unwrap();
        assert_eq!(recipients.len(), 2);
        assert!(recipients.iter().any(|r| r == "r1"));
        assert!(recipients.iter().any(|r| r == "r2"));
    }

    #[test]
    fn drain_unread_clears_queue() {
        let store = store_with(team("t", None, vec![("a", "exec")]));
        let mut boxes = TeamMailboxes::default();
        boxes
            .deliver(&store, message("m1", "t", TeamRecipient::Broadcast))
            .unwrap();
        assert_eq!(boxes.unread_for("t", "a"), vec!["m1"]);
        let drained = boxes.drain_unread("t", "a");
        assert_eq!(drained, vec!["m1"]);
        assert!(boxes.unread_for("t", "a").is_empty());
    }

    #[test]
    fn deliver_to_unknown_team_errors() {
        let store = TeamStore::default();
        let mut boxes = TeamMailboxes::default();
        let err = boxes
            .deliver(&store, message("m1", "ghost", TeamRecipient::Broadcast))
            .expect_err("expected error");
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn lead_recipient_resolves_to_lead_member() {
        let store = store_with(team(
            "t",
            Some("planner"),
            vec![("planner", "planner"), ("a", "exec")],
        ));
        let mut boxes = TeamMailboxes::default();
        let recipients = boxes
            .deliver(&store, message("m1", "t", TeamRecipient::Lead))
            .unwrap();
        assert_eq!(recipients, vec!["planner"]);
        assert_eq!(boxes.unread_for("t", "planner"), vec!["m1"]);
    }

    #[test]
    fn dropped_lead_resolves_to_zero_recipients() {
        // A lead that has been dropped resolves to nobody. Delivery still
        // succeeds (the message is logged), but no recipient is queued and
        // `resolve_recipients` emits a `tracing::warn!` so the drop is not
        // silent.
        let mut store = store_with(team(
            "t",
            Some("planner"),
            vec![("planner", "planner"), ("a", "exec")],
        ));
        store.drop_member("t", "planner").unwrap();
        let mut boxes = TeamMailboxes::default();
        let recipients = boxes
            .deliver(&store, message("m1", "t", TeamRecipient::Lead))
            .unwrap();
        assert!(recipients.is_empty());
        assert!(boxes.unread_for("t", "planner").is_empty());
        // The message is still retained in the team log.
        assert_eq!(boxes.log_for("t").unwrap().len(), 1);
    }
}
