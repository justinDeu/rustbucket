//! What runs a child agent. The host decides a spawn, keeps the run in its
//! table and tells the parent's clients; a backend only runs the child it is
//! handed and says how it ended. Scripts provide backends (`rb.spawn`), and
//! so does the host.

use anyhow::Result;
use rb_agent::agents::ChildPlan;
use rb_agent::session::SessionRecord;
use rb_schema::transcript::AgentNoticeStatus;
use rb_schema::usage::Usage;
use tokio_util::sync::CancellationToken;
/// Runs child agents. The engine decides a spawn (`authorize_spawn`), fires
/// `agent.spawn`, keeps the run in its table and tells the parent's clients;
/// the backend only runs the child it is handed and says how it ended.
#[async_trait::async_trait]
pub trait SpawnBackend: Send + Sync {
    /// The name `agent.spawn` hooks see as the backend.
    fn name(&self) -> &str;
    /// Start the child `plan` describes. `cancel` stops it: the run then
    /// ends promptly as cancelled. `claim` holds the child's session for
    /// this run: the backend moves it into what it returns, so it goes
    /// back when the run ends, fails to start, or is dropped mid-flight.
    async fn start(
        &self,
        plan: ChildPlan,
        claim: SpawnClaim,
        cancel: CancellationToken,
    ) -> Result<Box<dyn ChildRun>>;
    /// Run another turn of the finished child whose saved session record
    /// `record` is, in that session with its history. Only a backend that
    /// can reach the session can: the default refuses, and the host refuses
    /// a resume on any other backend before the run starts. The `claim`
    /// goes back when the call does.
    async fn resume(
        &self,
        _plan: ChildPlan,
        _record: SessionRecord,
        _claim: SpawnClaim,
        _cancel: CancellationToken,
    ) -> Result<Box<dyn ChildRun>> {
        Err(anyhow::anyhow!(
            "the {} backend cannot resume a finished child: its session lives in this daemon",
            self.name()
        ))
    }
}

/// A child session held for one run of it. The host claims the session
/// before the run starts, so no second run of the child races it, and
/// hands the claim here. Dropping it releases the session: a backend keeps
/// the claim in what it returns for exactly as long as the run — or its
/// failed start, or its abandoned future — still owes the child something,
/// and every one of those paths drops this once.
pub struct SpawnClaim {
    release: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl SpawnClaim {
    /// A claim around `release`, which the host supplies.
    pub fn new(release: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            release: Some(Box::new(release)),
        }
    }
}

impl Drop for SpawnClaim {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// A child agent started by a [`SpawnBackend`]. Dropping it before
/// [`ChildRun::wait`] returns stops the child.
#[async_trait::async_trait]
pub trait ChildRun: Send {
    async fn wait(self: Box<Self>) -> ChildOutcome;
}

/// How a child agent's run ended.
#[derive(Clone, Debug)]
pub struct ChildOutcome {
    pub status: AgentNoticeStatus,
    /// The child's last reply, or why it failed or stopped.
    pub output: String,
    /// The object the child recorded through `submit_result`, when the spawn
    /// asked for a schema and the child handed one in. The daemon validates
    /// it against that schema the same way it validates the tool's own call.
    pub result: Option<serde_json::Value>,
    /// What the child's requests used.
    pub usage: Usage,
}
