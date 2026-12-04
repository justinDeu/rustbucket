//! The daemon's runtime teams.

use crate::teams::{TeamMailboxes, TeamStore};
use rb_agent::turn::HeldCall;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};

/// Runtime team state, grouped behind one handle. Each field keeps its own lock; this only changes where the fields
/// live. Held as `Arc<TeamRuntime>` inside `Engine`.
pub(crate) struct TeamRuntime {
    /// Runtime team rosters. Lifetimes are tied to whatever session
    /// created them; cleared (per-session) on close_session.
    pub(crate) teams: RwLock<TeamStore>,
    pub(crate) mailboxes: RwLock<TeamMailboxes>,
    /// Held Allow tools per session. When a batch approval is emitted,
    /// tools that are auto-allowed (Allow) are stored here so they can
    /// be executed once the user responds to the Ask items.
    pub(crate) held_tools: Arc<Mutex<HashMap<String, Vec<HeldCall>>>>,
}

impl TeamRuntime {
    pub(crate) fn new() -> Self {
        Self {
            teams: RwLock::new(TeamStore::default()),
            mailboxes: RwLock::new(TeamMailboxes::default()),
            held_tools: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}
