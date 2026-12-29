//! Live delegation messages are context, never owner input or authorization.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentMessageTarget {
    Parent,
    Run {
        run_id: String,
    },
    /// A separate live session. Requires both owners’ consent.
    Session {
        session_id: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessageDelivery {
    Steer,
    Queue,
    Passive,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSend {
    pub action_id: String,
    pub target: AgentMessageTarget,
    pub message: String,
    pub delivery: AgentMessageDelivery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessageStatus {
    Queued,
    Delivered,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessageReceipt {
    pub action_id: String,
    pub sender_session_id: String,
    pub target_session_id: String,
    pub status: AgentMessageStatus,
    /// Set when the message woke a finished child of the sender: the child's
    /// run started with the message as its task, so nothing is queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed: Option<ResumedChild>,
}

/// The run a message to a finished child started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumedChild {
    pub spawn_id: String,
    pub alias: String,
    /// Always `running`: the run has started, and its end arrives as a
    /// notice, like any background child's.
    pub status: String,
}
