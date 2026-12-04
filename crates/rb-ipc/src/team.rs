//! Team DTOs: the flat wire forms of the runtime team types.

use serde::{Deserialize, Serialize};

/// Wire-format spec for a team member when the client constructs one.
/// Mirrors `agents::TeamTemplateMember` but optional `name` defaults
/// to the agent name.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeamMemberSpec {
    /// Member name within the team (defaults to `agent` when None).
    #[serde(default)]
    pub name: Option<String>,
    pub agent: String,
}

/// Wire form of `agents::TeamRecipient`. The client side avoids
/// pulling in the runtime types directly so the IPC stays a flat
/// schema.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TeamMessageRecipient {
    Lead,
    Member { name: String },
    Role { name: String },
    Broadcast,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamMessageKindSpec {
    Finding,
    Blocker,
    Request,
    Decision,
    Handoff,
    Status,
}

/// Lightweight view of a runtime team for `ListTeams` results.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeTeamInfo {
    pub id: String,
    pub name: String,
    pub session_id: String,
    pub lead: Option<String>,
    pub member_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeTeamMemberInfo {
    pub name: String,
    pub agent: String,
    pub status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeamMessageView {
    pub id: String,
    pub team_id: String,
    pub from: String,
    pub to: TeamMessageRecipient,
    pub kind: TeamMessageKindSpec,
    pub body: String,
    pub created_at: u64,
}
