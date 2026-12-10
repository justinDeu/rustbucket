//! Background shell jobs as clients and transcripts see them.

use serde::{Deserialize, Serialize};

/// Lifecycle state of a background shell job. Shared by the daemon's job
/// registry, the [`JobInfo`] snapshots clients render, and the
/// [`ContentBlock::JobNotice`] wake block. Serialized `snake_case`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// The command is still running.
    #[default]
    Running,
    /// The command ended by itself. `exit_code` carries how.
    Exited,
    /// A signal the harness did not send ended the command (an OOM kill, a
    /// `kill` from another shell). `signal` carries which.
    Signaled,
    /// The model, the user, a closing session or a shutting-down daemon
    /// stopped the command.
    Killed,
}

impl JobStatus {
    /// True for states that end the job's life.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, JobStatus::Running)
    }

    /// Lowercase label used in tool results, notices and the jobs view.
    pub fn label(&self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Exited => "exited",
            JobStatus::Signaled => "signaled",
            JobStatus::Killed => "killed",
        }
    }
}

/// One background job as clients see it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInfo {
    pub id: String,
    pub command: String,
    pub status: JobStatus,
    /// Exit code, once the command exited by itself.
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Terminating signal, when a signal ended the command.
    #[serde(default)]
    pub signal: Option<i32>,
    /// Unix seconds.
    pub started_at: u64,
    /// Unix seconds. Absent while running.
    #[serde(default)]
    pub finished_at: Option<u64>,
    /// Absolute path of the job's output file.
    pub log_path: String,
    /// Bytes of output written to the log so far.
    #[serde(default)]
    pub log_bytes: u64,
    /// Absolute directory the command started in. Absent from a job an older
    /// daemon reported.
    #[serde(default)]
    pub cwd: Option<String>,
}
