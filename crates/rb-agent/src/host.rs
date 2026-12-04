//! The types the turn loop shares with the host that drives it: the
//! session and provider handles and pending approvals.

use crate::session::SessionRecord;
use rb_providers::Provider;
use rb_tools::scope::ScopeNeed;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Type aliases for the shared per-session and shared-infrastructure
/// resources. Keeping them named makes it obvious at the call site that
/// these are reference-counted, not freshly built.
pub type SessionHandle = Arc<Mutex<SessionRecord>>;
pub type ProviderHandle = Arc<dyn Provider>;
pub type PendingApprovals = Arc<Mutex<HashMap<String, PendingApproval>>>;

#[derive(Clone, Debug)]
pub struct PendingApproval {
    pub session_id: String,
    pub tool_use_id: String,
    pub tool_name: String,
    pub args: serde_json::Value,
    /// Whether the tool's own permission request asked. A session or project
    /// answer then also becomes a standing allow for the tool. When only the
    /// path scope asked, it does not: the answer is about the directory.
    pub tool_asked: bool,
    /// Directories outside the workspace the user was asked to open for this
    /// call. A session answer adds them as workspace roots, a project answer
    /// also persists a standing allow for each.
    pub scope: Vec<ScopeNeed>,
    /// Everything the call may use outside the workspace once approved: the
    /// directories asked about and the ones the policy allowed. The run
    /// opens exactly these.
    pub settled: Vec<ScopeNeed>,
    /// Whether an answer for the session or the project may stand for
    /// later calls. Not when a rule of the config or a checkpoint asked: such
    /// an answer then approves this call alone.
    pub standing: bool,
    /// The user turn that paused on this approval. Its continuation runs as
    /// the same turn for the hooks, so a handler that pairs `turn.start`
    /// with `turn.complete` by id sees one user turn, not two. `None` for an
    /// approval that did not come from a turn.
    pub turn: Option<PausedTurn>,
}

/// Who a paused turn was, for its hooks.
#[derive(Clone, Debug)]
pub struct PausedTurn {
    pub turn_id: String,
    pub origin: rb_schema::hook::TurnOrigin,
}
