//! Work that outlives a turn: monitors and background shell jobs, side by
//! side.

mod monitor;
mod monitor_tools;
pub(crate) mod shell;
mod types;

pub use monitor_tools::MonitorCall;
pub(crate) use monitor_tools::monitor_tools;
pub(crate) use shell::job_tools;
pub use types::{Monitor, MonitorConfig, MonitorPredicate};

/// The daemon's live monitors, keyed by monitor id. Each one's parent session
/// closes it (`teardown_session_monitors`). The map is this module's: the
/// rest of the engine asks [`Monitors::session_has_armed`].
#[derive(Default)]
pub(crate) struct Monitors {
    map: tokio::sync::RwLock<std::collections::HashMap<String, Monitor>>,
}

impl Monitors {
    /// Whether a monitor of `session_id` has not ended yet.
    pub(crate) async fn session_has_armed(&self, session_id: &str) -> bool {
        self.armed_in(session_id).await.is_some()
    }

    /// How many monitors of `session_id` have not ended.
    pub(crate) async fn armed_count(&self, session_id: &str) -> usize {
        let monitors = self.map.read().await;
        let mut count = 0;
        for monitor in monitors
            .values()
            .filter(|monitor| monitor.parent_session_id == session_id)
        {
            if !monitor.status.lock().await.is_terminal() {
                count += 1;
            }
        }
        count
    }

    /// The id of a monitor of `session_id` that has not ended yet.
    pub(crate) async fn armed_in(&self, session_id: &str) -> Option<String> {
        let monitors = self.map.read().await;
        for monitor in monitors
            .values()
            .filter(|monitor| monitor.parent_session_id == session_id)
        {
            if !monitor.status.lock().await.is_terminal() {
                return Some(monitor.id.clone());
            }
        }
        None
    }

    /// Every monitor that has not ended: its id, session and command.
    pub(crate) async fn armed(&self) -> Vec<(String, String, String)> {
        let monitors = self.map.read().await;
        let mut armed = Vec::new();
        for monitor in monitors.values() {
            if !monitor.status.lock().await.is_terminal() {
                armed.push((
                    monitor.id.clone(),
                    monitor.parent_session_id.clone(),
                    monitor.config.command.clone(),
                ));
            }
        }
        armed.sort();
        armed
    }

    /// Test-only: put a monitor in the map, so a test can hold one armed
    /// without the tool call that usually does. It compiles only into a
    /// test build, where the caller lives.
    #[cfg(test)]
    #[doc(hidden)]
    pub(crate) async fn insert_for_test(&self, monitor: Monitor) {
        self.map.write().await.insert(monitor.id.clone(), monitor);
    }
}
