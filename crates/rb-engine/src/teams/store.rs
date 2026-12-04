//! Runtime teams: the members a lead created and where each one stands.

use anyhow::{Result, anyhow};
use rb_agent::agents::TeamPolicy;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RuntimeTeam {
    pub id: String,
    pub name: String,
    pub session_id: String,
    pub lead: Option<String>,
    pub members: BTreeMap<String, RuntimeTeamMember>,
    pub policy: TeamPolicy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RuntimeTeamMember {
    pub name: String,
    pub agent: String,
    pub status: TeamMemberStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamMemberStatus {
    Idle,
    Assigned,
    Running,
    Completed,
    Dropped,
    Failed,
}

#[derive(Clone, Debug, Default)]
pub struct TeamStore {
    teams: BTreeMap<String, RuntimeTeam>,
    active_children: BTreeMap<(String, String), String>,
}

impl TeamStore {
    pub fn create(&mut self, team: RuntimeTeam) -> Result<()> {
        if team.id.is_empty() {
            return Err(anyhow!("team id cannot be empty"));
        }
        if self.teams.contains_key(&team.id) {
            return Err(anyhow!("team {} already exists", team.id));
        }
        // `lead` is resolved against member names at delivery time (see
        // `resolve_recipients`). A lead that names a non-member would
        // silently route every `TeamRecipient::Lead` message to nobody
        // (`Ok(vec![])`), so reject it up front.
        if let Some(lead) = &team.lead
            && !team.members.contains_key(lead)
        {
            return Err(anyhow!("team {}: lead {lead} is not a member", team.id));
        }
        self.teams.insert(team.id.clone(), team);
        Ok(())
    }

    pub fn add_member(&mut self, team_id: &str, member: RuntimeTeamMember) -> Result<()> {
        let team = self
            .teams
            .get_mut(team_id)
            .ok_or_else(|| anyhow!("team {team_id} not found"))?;
        if team.members.contains_key(&member.name) {
            return Err(anyhow!(
                "team {team_id}: member {} already exists",
                member.name
            ));
        }
        team.members.insert(member.name.clone(), member);
        Ok(())
    }

    /// Run `f` against a single mutable member, resolving the team and member
    /// and producing the shared "team not found" / "member not found" errors.
    /// The status-transition methods below are all thin wrappers over this.
    fn with_member_mut<T>(
        &mut self,
        team_id: &str,
        member: &str,
        f: impl FnOnce(&mut RuntimeTeamMember) -> Result<T>,
    ) -> Result<T> {
        let team = self
            .teams
            .get_mut(team_id)
            .ok_or_else(|| anyhow!("team {team_id} not found"))?;
        let entry = team
            .members
            .get_mut(member)
            .ok_or_else(|| anyhow!("team {team_id}: member {member} not found"))?;
        f(entry)
    }

    pub fn drop_member(&mut self, team_id: &str, member: &str) -> Result<()> {
        self.with_member_mut(team_id, member, |entry| {
            entry.status = TeamMemberStatus::Dropped;
            Ok(())
        })
    }

    pub fn assign_member(&mut self, team_id: &str, member: &str) -> Result<()> {
        self.with_member_mut(team_id, member, |entry| {
            if entry.status == TeamMemberStatus::Dropped {
                return Err(anyhow!(
                    "team {team_id}: member {member} is dropped and cannot be assigned"
                ));
            }
            entry.status = TeamMemberStatus::Assigned;
            Ok(())
        })
    }

    pub fn mark_running(
        &mut self,
        team_id: &str,
        member: &str,
        child_session_id: String,
    ) -> Result<()> {
        self.with_member_mut(team_id, member, |entry| {
            entry.status = TeamMemberStatus::Running;
            Ok(())
        })?;
        self.active_children
            .insert((team_id.to_owned(), member.to_owned()), child_session_id);
        Ok(())
    }

    pub fn active_child(&self, team_id: &str, member: &str) -> Option<&str> {
        self.active_children
            .get(&(team_id.to_owned(), member.to_owned()))
            .map(String::as_str)
    }

    pub fn mark_completed(&mut self, team_id: &str, member: &str, success: bool) -> Result<()> {
        self.with_member_mut(team_id, member, |entry| {
            entry.status = if success {
                TeamMemberStatus::Completed
            } else {
                TeamMemberStatus::Failed
            };
            Ok(())
        })?;
        self.active_children
            .remove(&(team_id.to_owned(), member.to_owned()));
        Ok(())
    }

    pub fn get(&self, team_id: &str) -> Option<&RuntimeTeam> {
        self.teams.get(team_id)
    }

    pub fn list_for_session(&self, session_id: &str) -> Vec<RuntimeTeam> {
        self.teams
            .values()
            .filter(|t| t.session_id == session_id)
            .cloned()
            .collect()
    }

    /// The members of `session_id`'s teams that have a child running now:
    /// `(team name, member, child session)`. A team that exists but runs
    /// nothing is not work a swap waits for.
    pub fn running_members(&self, session_id: &str) -> Vec<(String, String, String)> {
        self.active_children
            .iter()
            .filter_map(|((team_id, member), child)| {
                let team = self.teams.get(team_id)?;
                (team.session_id == session_id)
                    .then(|| (team.name.clone(), member.clone(), child.clone()))
            })
            .collect()
    }

    pub fn list_all(&self) -> Vec<RuntimeTeam> {
        self.teams.values().cloned().collect()
    }

    /// Remove every team owned by `session_id` and return the ids of the
    /// teams that were removed, so callers can drop associated per-team
    /// state (e.g. mailboxes). Used by `close_session` cleanup.
    pub fn remove_for_session(&mut self, session_id: &str) -> Vec<String> {
        let ids: Vec<String> = self
            .teams
            .iter()
            .filter(|(_, team)| team.session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            self.teams.remove(id);
            self.active_children.retain(|(team_id, _), _| team_id != id);
        }
        ids
    }

    pub fn active_member_names(&self, team_id: &str) -> Vec<String> {
        let Some(team) = self.teams.get(team_id) else {
            return Vec::new();
        };
        team.members
            .values()
            .filter(|m| m.status != TeamMemberStatus::Dropped)
            .map(|m| m.name.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn team(id: &str, members: Vec<(&str, &str)>) -> RuntimeTeam {
        let mut member_map = BTreeMap::new();
        for (name, agent) in members {
            member_map.insert(
                name.to_string(),
                RuntimeTeamMember {
                    name: name.to_string(),
                    agent: agent.to_string(),
                    status: TeamMemberStatus::Idle,
                },
            );
        }
        RuntimeTeam {
            id: id.to_string(),
            name: id.to_string(),
            session_id: "session-1".to_string(),
            lead: None,
            members: member_map,
            policy: TeamPolicy::default(),
        }
    }

    #[test]
    fn add_member_changes_only_target_team() {
        let mut store = TeamStore::default();
        store.create(team("alpha", vec![("a", "explore")])).unwrap();
        store.create(team("beta", vec![("b", "executor")])).unwrap();
        store
            .add_member(
                "alpha",
                RuntimeTeamMember {
                    name: "c".to_string(),
                    agent: "reviewer".to_string(),
                    status: TeamMemberStatus::Idle,
                },
            )
            .unwrap();
        assert_eq!(store.get("alpha").unwrap().members.len(), 2);
        assert_eq!(store.get("beta").unwrap().members.len(), 1);
    }

    #[test]
    fn drop_member_marks_as_dropped() {
        let mut store = TeamStore::default();
        store
            .create(team("t", vec![("mapper", "explore")]))
            .unwrap();
        store.drop_member("t", "mapper").unwrap();
        assert_eq!(
            store.get("t").unwrap().members["mapper"].status,
            TeamMemberStatus::Dropped
        );
    }

    #[test]
    fn assign_dropped_member_fails() {
        let mut store = TeamStore::default();
        store.create(team("t", vec![("m", "explore")])).unwrap();
        store.drop_member("t", "m").unwrap();
        let err = store
            .assign_member("t", "m")
            .expect_err("dropped should reject assignment");
        assert!(err.to_string().contains("dropped"));
    }

    #[test]
    fn duplicate_member_rejected() {
        let mut store = TeamStore::default();
        store.create(team("t", vec![("m", "explore")])).unwrap();
        let err = store
            .add_member(
                "t",
                RuntimeTeamMember {
                    name: "m".to_string(),
                    agent: "executor".to_string(),
                    status: TeamMemberStatus::Idle,
                },
            )
            .expect_err("duplicate member should be rejected");
        assert!(err.to_string().contains("already exists"));
    }

    #[test]
    fn list_for_session_filters_correctly() {
        let mut store = TeamStore::default();
        let mut t1 = team("t1", vec![("m", "explore")]);
        t1.session_id = "session-A".to_string();
        let mut t2 = team("t2", vec![("m", "explore")]);
        t2.session_id = "session-B".to_string();
        store.create(t1).unwrap();
        store.create(t2).unwrap();

        let teams = store.list_for_session("session-A");
        assert_eq!(teams.len(), 1);
        assert_eq!(teams[0].id, "t1");
    }

    #[test]
    fn active_members_excludes_dropped() {
        let mut store = TeamStore::default();
        store
            .create(team(
                "t",
                vec![("a", "explore"), ("b", "executor"), ("c", "reviewer")],
            ))
            .unwrap();
        store.drop_member("t", "b").unwrap();
        let active = store.active_member_names("t");
        assert_eq!(active, vec!["a", "c"]);
    }

    #[test]
    fn running_member_tracks_only_its_live_child() {
        let mut store = TeamStore::default();
        store.create(team("t", vec![("m", "explore")])).unwrap();
        store.assign_member("t", "m").unwrap();
        store.mark_running("t", "m", "child-1".into()).unwrap();
        assert_eq!(store.active_child("t", "m"), Some("child-1"));
        store.mark_completed("t", "m", true).unwrap();
        assert_eq!(store.active_child("t", "m"), None);
    }

    #[test]
    fn duplicate_team_id_rejected() {
        let mut store = TeamStore::default();
        store.create(team("t", vec![("m", "explore")])).unwrap();
        let err = store
            .create(team("t", vec![("m", "explore")]))
            .expect_err("duplicate id should be rejected");
        assert!(err.to_string().contains("already exists"));
    }

    #[test]
    fn create_rejects_lead_not_in_members() {
        let mut store = TeamStore::default();
        let mut t = team("t", vec![("a", "explore")]);
        t.lead = Some("ghost".to_string());
        let err = store
            .create(t)
            .expect_err("non-member lead should be rejected");
        assert!(err.to_string().contains("lead"));
        assert!(err.to_string().contains("ghost"));
    }
}
