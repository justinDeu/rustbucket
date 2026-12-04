//! Who owned each session's input before a handoff, carried to the daemon
//! that takes over.
//!
//! Every client reconnects to the new daemon in the same millisecond, and
//! the bus gives input to the first one to attach. Without this a read-only
//! `rustbucket attach` can win and the TUI that was typing is locked out. The old
//! daemon writes `<data_dir>/handoff/owners.json` (an object of session id to
//! the `instance` the owner said in `Hello`), and the new one reserves each
//! session's input for that instance for [`RESERVATION`].
//!
//! The file is outside `sessions/`, so it is not part of the checkpoint digest.

use crate::Engine;
use anyhow::Result;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long a restored owner has to reconnect before the first attacher
/// owns the input again.
pub const RESERVATION: Duration = Duration::from_secs(10);

const FILE: &str = "handoff/owners.json";

impl Engine {
    /// Write the instance of every live session's input owner. Called by the
    /// checkpoint, before the sessions are saved. The file is written even
    /// when no session has an owner, so a stale one from an earlier handoff
    /// that never finished does not outlive this checkpoint.
    pub(crate) async fn write_handoff_owners(&self) -> Result<()> {
        use std::io::Write;
        let owners: HashMap<String, String> = self
            .sessions
            .buses()
            .await
            .iter()
            .filter_map(|(id, bus)| Some((id.clone(), bus.owner_instance()?)))
            .collect();
        let path = self.paths.data_dir.join(FILE);
        let dir = path.parent().expect("owners file directory");
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec(&owners)?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    /// Take the owners the daemon before the handoff left, and keep each
    /// session's input for its instance for [`RESERVATION`]. A bus made for
    /// the session from now on reserves it as it is inserted, and the
    /// buses that exist now reserve it here. The file is removed, so a later
    /// start does not read it again. A missing or unreadable file keeps
    /// nothing.
    pub fn restore_handoff_owners(&self) {
        let path = self.paths.data_dir.join(FILE);
        let owners = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<HashMap<String, String>>(&bytes)
                .map_err(|error| {
                    tracing::warn!(%error, "ignoring an unreadable handoff owners file");
                })
                .unwrap_or_default(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(%error, "could not read the handoff owners file");
                HashMap::new()
            }
        };
        if let Err(error) = std::fs::remove_file(&path) {
            tracing::warn!(%error, "could not remove the handoff owners file");
        }
        if owners.is_empty() {
            return;
        }
        self.sessions
            .hold_handoff_owners(owners, Instant::now() + RESERVATION);
        // The map is held before the buses are read, so a bus inserted
        // meanwhile is reserved by its insert or by this read.
        if let Some(buses) = self.sessions.try_buses() {
            self.sessions.reserve_owners_of(&buses);
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            // A writer holds the buses right now: wait for it off this
            // thread.
            let sessions = self.sessions.clone();
            runtime.spawn(async move {
                let buses = sessions.buses().await;
                sessions.reserve_owners_of(&buses);
            });
        }
    }
}
