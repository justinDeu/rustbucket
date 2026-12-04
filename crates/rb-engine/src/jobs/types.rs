//! Monitors: what one is armed with and the predicate that ends it.

use crate::*;

/// A live daemon-side monitor (issue #94): a bounded periodic shell check that
/// wakes its originating session when it reaches a terminal state. The timer
/// task runs on `tokio::time::interval`; `cancel` stops it cooperatively (and
/// SIGKILLs any in-flight check's process group) and `status` records the
/// terminal outcome so it is reported exactly once.
pub struct Monitor {
    pub id: String,
    pub parent_session_id: String,
    pub config: MonitorConfig,
    pub cancel: CancellationToken,
    /// Set once when the timer task is spawned; taken on teardown.
    pub handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    pub status: Mutex<rb_ipc::MonitorStatus>,
}

/// Immutable configuration for a monitor, parsed from the `monitor_register`
/// tool input and clamped to safe bounds.
#[derive(Clone, Debug)]
pub struct MonitorConfig {
    pub command: String,
    pub cwd: std::path::PathBuf,
    /// Poll interval between checks.
    pub every: std::time::Duration,
    /// Total deadline; the monitor times out if no predicate matches by then.
    pub timeout: std::time::Duration,
    /// Per-check timeout (clamped by the shell tool's `MAX_TIMEOUT_SECS`).
    pub check_timeout: std::time::Duration,
    /// Required terminal-success predicate.
    pub success: MonitorPredicate,
    /// Optional terminal-failure predicate; matched before `success`.
    pub failure: Option<MonitorPredicate>,
}

/// A check-result predicate. At least one field is set (enforced at parse);
/// a predicate matches when every set field matches the check's outcome.
#[derive(Clone, Debug)]
pub struct MonitorPredicate {
    pub exit_code: Option<i32>,
    pub output_contains: Option<String>,
}

impl MonitorPredicate {
    /// True when every set field matches. `exit` is `None` when the check was
    /// killed by a signal (no exit code), which never satisfies an
    /// `exit_code` requirement.
    pub(crate) fn matches(&self, exit: Option<i32>, output: &str) -> bool {
        if let Some(want) = self.exit_code
            && exit != Some(want)
        {
            return false;
        }
        if let Some(needle) = &self.output_contains
            && !output.contains(needle.as_str())
        {
            return false;
        }
        true
    }
}
