//! Self-dev rights: a property of a session, not of the daemon. A session
//! that has them gets `selfdev_reload`, and its agent may move the daemon
//! onto a binary it built in the session's workspace.
//!
//! Only the owner grants them: `rustbucket --self-dev` (new or resumed) or
//! `/selfdev on` typed in the TUI. Nothing grants them by itself, a trusted
//! workspace included. The host checks that the request comes from outside
//! the daemon's own processes before it reaches the engine, and a session
//! such a process opens has none. Child agents never have them.

use crate::Engine;
use anyhow::{Result, anyhow};
use rb_ipc::ServerEvent;
use rb_schema::session::{SelfDevGrant, SelfDevSource};
use std::path::{Path, PathBuf};

/// The checkout a grant covers: the project root of `cwd`, canonical.
pub(crate) fn workspace_of(cwd: &str) -> PathBuf {
    let root = rb_tools::workspace::project_root(Path::new(cwd));
    std::fs::canonicalize(&root).unwrap_or(root)
}

/// The rights a top-level session opens with. The flag grants them, and a
/// grant the record holds stays. A grant an old build gave a trusted
/// checkout by itself (`TrustedCheckout`) is dropped. A session that a
/// process the daemon started opens (`from_daemon_process`, its tool
/// marker) has none: the open refuses its resume of a session with a grant
/// before it gets here, and the flag gives it nothing.
pub(crate) fn grant_at_open(
    cwd: &str,
    flag: bool,
    saved: Option<SelfDevGrant>,
    from_daemon_process: bool,
) -> Option<SelfDevGrant> {
    if from_daemon_process {
        return None;
    }
    if flag {
        return Some(SelfDevGrant {
            workspace: workspace_of(cwd).display().to_string(),
            granted_by: SelfDevSource::Flag,
            granted_at: rb_schema::transcript::now_unix(),
        });
    }
    saved.filter(|saved| saved.granted_by != SelfDevSource::TrustedCheckout)
}

impl Engine {
    /// `/selfdev on|off`: give or take `session_id`'s self-dev rights. The
    /// host checked that the session's owner asked, from outside the daemon.
    /// Replies `StatusChanged` with the session's status.
    pub async fn set_selfdev(&self, session_id: &str, enabled: bool) -> Result<ServerEvent> {
        let _operation = self.admit_start()?;
        let handle = self
            .get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let grant = {
            let mut record = handle.lock().await;
            if record.parent_id.is_some() {
                return Err(anyhow!("a child agent's session has no self-dev rights"));
            }
            record.selfdev = enabled.then(|| SelfDevGrant {
                workspace: workspace_of(record.working_dir.as_deref().unwrap_or("."))
                    .display()
                    .to_string(),
                granted_by: SelfDevSource::Slash,
                granted_at: rb_schema::transcript::now_unix(),
            });
            self.log.save_durable(&record).await?;
            record.selfdev.clone()
        };
        self.sessions.set_selfdev(session_id, grant);
        self.update_status(session_id, |status| status.set_self_dev(enabled))
            .await;
        let status = self
            .status_snapshot(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        Ok(ServerEvent::StatusChanged { status })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(granted_by: SelfDevSource) -> SelfDevGrant {
        SelfDevGrant {
            workspace: "/w".into(),
            granted_by,
            granted_at: 1,
        }
    }

    #[test]
    fn only_the_flag_and_a_saved_owner_grant_give_rights() {
        let dir = rb_testing::TestDir::new();
        let cwd = dir.to_str().unwrap();
        assert!(grant_at_open(cwd, false, None, false).is_none());
        let flagged = grant_at_open(cwd, true, None, false).unwrap();
        assert_eq!(flagged.granted_by, SelfDevSource::Flag);
        // A grant survives a resume without the flag.
        let kept = grant_at_open(cwd, false, Some(flagged.clone()), false);
        assert_eq!(kept, Some(flagged));
        let slash = saved(SelfDevSource::Slash);
        assert_eq!(
            grant_at_open(cwd, false, Some(slash.clone()), false),
            Some(slash)
        );
        // What an old build's trusted-checkout grant left in a record goes.
        let checkout = saved(SelfDevSource::TrustedCheckout);
        assert!(grant_at_open(cwd, false, Some(checkout), false).is_none());
    }

    #[test]
    fn a_session_a_daemon_process_opens_has_no_rights() {
        let dir = rb_testing::TestDir::new();
        let cwd = dir.to_str().unwrap();
        assert!(grant_at_open(cwd, true, None, true).is_none());
        for source in [SelfDevSource::Flag, SelfDevSource::Slash] {
            assert!(grant_at_open(cwd, false, Some(saved(source)), true).is_none());
            assert!(grant_at_open(cwd, true, Some(saved(source)), true).is_none());
        }
    }
}
