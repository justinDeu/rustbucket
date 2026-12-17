//! A session's status: what a status line shows, kept up to date from the
//! events the session sends and the settings the engine changes.
//!
//! The bus owns one tracker per session and sends a `Status` event after
//! each event or change that alters the snapshot, so a client never works the
//! figures out itself. The percent, the cost and the counts are the daemon's
//! to say.

use crate::Engine;
use rb_ipc::ServerEvent;
use rb_schema::model::ReasoningEffort;
use rb_schema::status::{ContextStatus, StatusSnapshot, UsageSplit};
use rb_schema::transcript::ContentBlock;
use rb_schema::usage::SubscriptionUsage;
use rb_tools::git_status::Reading;
use std::collections::BTreeSet;
use std::sync::Arc;

/// The status of one session. Silent until [`StatusTracker::seed`] gives it
/// the settings the session opened with, so a bus nobody opened a session on
/// (a child agent's) sends none.
#[derive(Debug, Default)]
pub struct StatusTracker {
    snapshot: StatusSnapshot,
    seeded: bool,
    /// What the clients were last sent. Only a difference is sent again.
    published: Option<StatusSnapshot>,
    jobs: BTreeSet<String>,
    agents: BTreeSet<String>,
    /// A compaction's own request is about to report its usage, which is not
    /// a response of the conversation.
    compaction_usage_next: bool,
    /// Woken when a tool finished, which may have changed the work tree: the
    /// session's git watch reads the repository again. See
    /// [`crate::git_watch`].
    git_wake: Option<Arc<crate::git_watch::Wake>>,
}

impl StatusTracker {
    /// Start from `snapshot`, the session as it opened. Nothing is published:
    /// the reply that opens the session carries it. A second seed is ignored,
    /// because a session reopened on a live bus has kept its figures current.
    pub fn seed(&mut self, snapshot: StatusSnapshot) {
        if self.seeded {
            return;
        }
        self.snapshot = snapshot;
        self.seeded = true;
        self.published = Some(self.current());
    }

    pub fn is_seeded(&self) -> bool {
        self.seeded
    }

    /// The snapshot as it stands.
    pub fn current(&self) -> StatusSnapshot {
        StatusSnapshot {
            running_jobs: self.jobs.len() as u32,
            running_agents: self.agents.len() as u32,
            ..self.snapshot.clone()
        }
    }

    /// The snapshot, when it differs from the last one published.
    ///
    /// The bus asks after every event, a streamed token included, so the
    /// unchanged case compares in place and clones nothing.
    pub fn take_change(&mut self) -> Option<StatusSnapshot> {
        if !self.seeded {
            return None;
        }
        self.snapshot.running_jobs = self.jobs.len() as u32;
        self.snapshot.running_agents = self.agents.len() as u32;
        if self.published.as_ref() == Some(&self.snapshot) {
            return None;
        }
        self.published = Some(self.snapshot.clone());
        self.published.clone()
    }

    pub fn set_selection(&mut self, provider: &str, model: &str, window: Option<u32>) {
        if self.snapshot.provider != provider {
            self.snapshot.rate_limits = None;
        }
        self.snapshot.provider = provider.to_string();
        self.snapshot.model = model.to_string();
        self.snapshot.context = ContextStatus::of(self.snapshot.context.used, window);
    }

    /// The context window `provider`'s `model` has now, for a session that
    /// still runs it. A session that moved to another model in the meantime
    /// got that model's window when it moved.
    pub fn set_window_of(&mut self, provider: &str, model: &str, window: Option<u32>) {
        if self.snapshot.provider == provider && self.snapshot.model == model {
            self.snapshot.context = ContextStatus::of(self.snapshot.context.used, window);
        }
    }

    pub fn set_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.snapshot.effort = effort;
    }

    pub fn set_mode(&mut self, mode: &str) {
        self.snapshot.mode = mode.to_string();
    }

    pub fn set_self_dev(&mut self, on: bool) {
        self.snapshot.self_dev = on;
    }

    /// The messages typed during a turn that wait for it to end.
    pub fn set_queued_inputs(&mut self, count: u32) {
        self.snapshot.queued_inputs = count;
    }

    /// What the last read of the working directory's repository found. A
    /// read that got no answer keeps the last state and marks it stale, so a
    /// status line can say it may be out of date, and a repository that was
    /// never read stays unshown.
    pub fn set_git(&mut self, reading: Reading) {
        match reading {
            Reading::Repo(git) => self.snapshot.git = Some(git),
            Reading::NotRepo => self.snapshot.git = None,
            Reading::Unknown => {
                if let Some(git) = &mut self.snapshot.git {
                    git.stale = true;
                }
            }
        }
    }

    /// Wake `wake` whenever a tool of the session finishes.
    pub(crate) fn set_git_wake(&mut self, wake: Arc<crate::git_watch::Wake>) {
        self.git_wake = Some(wake);
    }

    /// Fold in an event the session is about to send.
    pub fn observe(&mut self, event: &ServerEvent) {
        match event {
            ServerEvent::UsageUpdated {
                turn,
                last_context_tokens,
                session_cost,
                breakdown,
                ..
            } => {
                self.snapshot.context = ContextStatus::of(
                    u64::from(*last_context_tokens),
                    self.snapshot.context.window,
                );
                self.snapshot.session_cost = *session_cost;
                self.snapshot.breakdown = breakdown.clone();
                let compaction = std::mem::take(&mut self.compaction_usage_next);
                if !compaction && turn.total_tokens() > 0 {
                    self.snapshot.last_usage = Some(UsageSplit::of(turn));
                }
            }
            ServerEvent::CompactionFinished {
                last_context_tokens,
                ..
            } => {
                self.snapshot.context = ContextStatus::of(
                    u64::from(*last_context_tokens),
                    self.snapshot.context.window,
                );
                self.snapshot.breakdown = None;
                // The compaction's `UsageUpdated` follows at once.
                self.compaction_usage_next = true;
            }
            ServerEvent::MessageAdded { message } => {
                for block in &message.content {
                    if let ContentBlock::OutputsCleared { tokens_after, .. } = block {
                        self.snapshot.context = ContextStatus::of(
                            u64::from(*tokens_after),
                            self.snapshot.context.window,
                        );
                        self.snapshot.breakdown = None;
                    }
                }
            }
            ServerEvent::ProviderChanged { provider, .. } => {
                if self.snapshot.provider != *provider {
                    self.snapshot.rate_limits = None;
                }
            }
            ServerEvent::SubscriptionUsageUpdated { usage, provider } => {
                if provider
                    .as_deref()
                    .is_none_or(|name| name == self.snapshot.provider)
                {
                    self.snapshot.rate_limits = windows(usage);
                }
            }
            ServerEvent::SessionRewound {
                permission_mode,
                last_context_tokens,
                session_cost,
                provider,
                model,
                reasoning_effort,
                context_window,
                ..
            } => {
                self.snapshot.provider = provider.clone();
                self.snapshot.model = model.clone();
                self.snapshot.effort = *reasoning_effort;
                self.snapshot.mode = permission_mode.clone();
                self.snapshot.context =
                    ContextStatus::of(u64::from(*last_context_tokens), *context_window);
                self.snapshot.session_cost = *session_cost;
                // The response the split described may be gone, and the
                // transcript the breakdown described with it.
                self.snapshot.last_usage = None;
                self.snapshot.breakdown = None;
            }
            ServerEvent::ToolExecuted { .. } | ServerEvent::ToolError { .. } => {
                // A stored wake, so a burst of results is one read.
                if let Some(wake) = &self.git_wake {
                    wake.changed();
                }
            }
            ServerEvent::JobUpdated { job, .. } => {
                if job.status.is_terminal() {
                    self.jobs.remove(&job.id);
                } else {
                    self.jobs.insert(job.id.clone());
                }
            }
            ServerEvent::ChildSpawned {
                child_session_id, ..
            } => {
                self.agents.insert(child_session_id.clone());
            }
            ServerEvent::ChildFinished {
                child_session_id, ..
            } => {
                self.agents.remove(child_session_id);
            }
            _ => {}
        }
    }
}

impl Engine {
    /// Change a session's status beyond what its events tell. A change goes to
    /// the session's clients. Nothing happens for a session that is not open.
    pub(crate) async fn update_status(
        &self,
        session_id: &str,
        change: impl FnOnce(&mut StatusTracker),
    ) {
        if let Some(bus) = self.get_bus(session_id).await {
            bus.update_status(change);
        }
    }

    /// Read the repository of `session_id`'s working directory again, soon:
    /// a client asks when its terminal gets focus back. The new state goes
    /// out as a status change, when it is one.
    pub fn refresh_git_status(&self, session_id: &str) {
        self.git_watches.poke(session_id);
    }

    /// The status of an open session as it stands, for a reply to a client
    /// that opens or attaches.
    pub async fn status_snapshot(&self, session_id: &str) -> Option<StatusSnapshot> {
        self.get_bus(session_id).await?.status()
    }
}

/// The windows of a provider that reports some, or nothing.
fn windows(usage: &SubscriptionUsage) -> Option<SubscriptionUsage> {
    (usage.five_hour.is_some() || usage.weekly.is_some()).then(|| usage.clone())
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
