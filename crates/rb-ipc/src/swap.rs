//! What clients hear of a daemon swap and of the updater: the wait set a
//! drain reports, the phases of a swap, and what the update check found.
//!
//! The daemon decides and runs all of it. A client only shows these: the TUI
//! hands each to the UI's Lua as an event of the same name
//! (`daemon.swap.waiting`, `update.available`, ...), and `rustbucket update`
//! prints them.

use serde::{Deserialize, Serialize};

/// What a piece of work the drain waits for is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    /// A running turn, or one that waits for an approval's answer.
    Turn,
    /// A child agent a turn started, or an active team.
    Child,
    /// An armed monitor.
    Monitor,
    /// A background shell job, or a durable development operation.
    Job,
    /// Admitted work that is none of the above: a hook, a served call, a
    /// notice being delivered.
    Work,
}

/// One piece of work a drain waits for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitItem {
    pub kind: WaitKind,
    /// The session the work belongs to. Empty for work of the daemon.
    #[serde(default)]
    pub session: String,
    /// What to show for it: the session's title, a command.
    #[serde(default)]
    pub title: String,
    /// Unix seconds: when the work started, or when the drain first saw it.
    pub since: u64,
    /// The process, for a job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// What the owner names it by to stop it: a monitor's id (`/monitor
    /// cancel <id>`), an agent run's, a job's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// Who asked for a swap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "by")]
pub enum SwapRequester {
    /// `rustbucket update` or `update --rollback` in a terminal.
    Cli,
    /// A pending update the daemon applied in an idle window.
    Idle,
    /// A `selfdev_reload` call, parked in its session.
    Session { session_id: String, call_id: String },
}

/// The phase a swap failed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapPhase {
    /// Before the old daemon stopped: it keeps running.
    Drain,
    /// The new daemon did not start, load the checkpoint or answer.
    Start,
    /// The supervisor itself failed.
    Supervisor,
}

/// A swap's progress, as the daemon tells its clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum SwapEvent {
    Requested {
        generation: u64,
        from_build: String,
        to_build: String,
        /// Where the binary comes from: `update:<sequence>`,
        /// `selfdev:<workspace>@<commit>`, `rollback`.
        provenance: String,
        requested_by: Vec<SwapRequester>,
    },
    /// What the drain waits for, on change and every tick.
    Waiting {
        generation: u64,
        wait: Vec<WaitItem>,
        elapsed_ms: u64,
        /// Maximum seconds until the next poll. Older servers omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refresh_secs: Option<u64>,
    },
    /// The drain is over: the old daemon checkpoints and hands over.
    Switching { generation: u64, to_build: String },
    Committed {
        generation: u64,
        from_build: String,
        to_build: String,
        sessions_kept: u32,
    },
    RolledBack {
        generation: u64,
        phase: SwapPhase,
        reason: String,
        /// The end of the new daemon's log.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        log_tail: Vec<String>,
    },
    /// The swap stopped before the old daemon did: it keeps running. An
    /// update stays installed and is applied in a later idle window.
    Cancelled { generation: u64, reason: String },
}

impl SwapEvent {
    /// The event name a client hands the UI.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Requested { .. } => "daemon.swap.requested",
            Self::Waiting { .. } => "daemon.swap.waiting",
            Self::Switching { .. } => "daemon.swap.switching",
            Self::Committed { .. } => "daemon.swap.committed",
            Self::RolledBack { .. } => "daemon.swap.rolled_back",
            Self::Cancelled { .. } => "daemon.swap.cancelled",
        }
    }

    pub fn generation(&self) -> u64 {
        match self {
            Self::Requested { generation, .. }
            | Self::Waiting { generation, .. }
            | Self::Switching { generation, .. }
            | Self::Committed { generation, .. }
            | Self::RolledBack { generation, .. }
            | Self::Cancelled { generation, .. } => *generation,
        }
    }

    /// Whether the swap is over with this event.
    pub fn is_outcome(&self) -> bool {
        matches!(
            self,
            Self::Committed { .. } | Self::RolledBack { .. } | Self::Cancelled { .. }
        )
    }
}

/// What the update check found and did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum UpdateEvent {
    /// A newer build is published on the channel.
    Available {
        from_sequence: Option<u64>,
        to_sequence: u64,
        version: String,
        #[serde(default)]
        changes: Vec<String>,
    },
    /// It is downloaded and verified, ready to install.
    Staged { sequence: u64, version: String },
    /// It replaced the binary in the install directory.
    Installed {
        from_sequence: Option<u64>,
        to_sequence: u64,
        version: String,
    },
}

impl UpdateEvent {
    /// The event name a client hands the UI.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Available { .. } => "update.available",
            Self::Staged { .. } => "update.staged",
            Self::Installed { .. } => "update.installed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_carry_their_phase_and_ui_name() {
        let event = SwapEvent::Waiting {
            generation: 3,
            wait: vec![WaitItem {
                kind: WaitKind::Turn,
                session: "s".into(),
                title: "fix the build".into(),
                since: 10,
                pid: None,
                id: None,
            }],
            elapsed_ms: 1500,
            refresh_secs: Some(5),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["kind"], "waiting");
        assert_eq!(json["wait"][0]["kind"], "turn");
        assert_eq!(event.name(), "daemon.swap.waiting");
        let back: SwapEvent = serde_json::from_value(json).unwrap();
        assert_eq!(back, event);
        let requested = SwapRequester::Session {
            session_id: "s".into(),
            call_id: "c".into(),
        };
        assert_eq!(
            serde_json::to_value(&requested).unwrap(),
            serde_json::json!({"by": "session", "session_id": "s", "call_id": "c"})
        );
    }
}
