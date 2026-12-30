//! What a client shows of a session, kept from the daemon's events: the
//! transcript and the reply streaming into it, the provider and model, the
//! permission mode, the approval waiting, usage and cost, jobs, workspace
//! roots, teams and runs. [`reduce`] applies one event. The TUI draws this
//! view, and a dashboard or a test reduces events with the same code. What
//! only a terminal needs (scroll position, queued input cards, the live tail
//! of a running tool, the git feed) is the TUI's own.

mod reduce;
pub mod search;

pub use reduce::reduce;

use rb_ipc::{
    JobInfo, McpResourceInfo, McpServerInfo, ProviderInfo, QueuedInput, TranscriptMessage, TurnInfo,
};
pub use rb_schema::status::StatusSnapshot;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The daemon's state of one session, as this client knows it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionView {
    /// Scoped read-only child view; parent continues reducing normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<ChildObservation>,
    pub session_id: Option<String>,
    pub working_dir: Option<String>,
    /// The session's workspace: the working directory first, then the
    /// directories added to it. The session-info panel lists them.
    pub workspace_roots: Vec<WorkspaceRootView>,
    pub provider: ProviderSnapshot,
    pub model: ModelSnapshot,
    pub permission: PermissionSnapshot,
    /// Last accepted effective mode authority. Not serialized: a restored view
    /// must obtain a fresh daemon snapshot before comparing revisions.
    #[serde(skip)]
    pub mode_authority: Option<rb_ipc::ModeStamp>,
    #[serde(skip)]
    pub mode_authority_session: Option<String>,
    /// Incarnations superseded by a reconnect for this session.
    #[serde(skip)]
    pub retired_mode_incarnations: std::collections::HashSet<String>,
    pub transcript: TranscriptSnapshot,
    pub approval: ApprovalSnapshot,
    pub usage: UsageSnapshot,
    /// What the daemon last said about the session's state at a glance:
    /// context use, cost, rate limits, jobs and agents. The status line reads
    /// these figures, so every client shows what the daemon worked out.
    #[serde(default)]
    pub status: StatusSnapshot,
    /// What the session has spent, as the daemon last reported it: one row
    /// per model response, and the totals per model. A report replaces the
    /// rows; a response's usage event adds the row it booked.
    #[serde(default)]
    pub cost: CostSnapshot,
    /// Latest account-wide limits query, keyed by registered provider.
    #[serde(default)]
    pub provider_usage: BTreeMap<String, rb_schema::usage::ProviderUsage>,
    /// Incremented on accepted replies; presentation may use it to detect updates.
    #[serde(default)]
    pub provider_usage_generation: u64,
    #[serde(default)]
    pub provider_usage_pending: bool,
    #[serde(default, skip_serializing)]
    pub provider_usage_request_id: Option<String>,
    #[serde(default, skip_serializing)]
    pub provider_usage_epoch: u64,
    pub runs: RunSnapshot,
    /// The session's tree and the clients attached to it, kept from the
    /// daemon's events with no request of its own.
    #[serde(default)]
    pub live: LiveSnapshot,
    /// Background shell jobs of the session, for the status line and the
    /// jobs view.
    #[serde(default)]
    pub jobs: JobsSnapshot,
    pub teams: TeamSnapshot,
    pub pipelines: PipelineSnapshot,
    pub shared_context: SharedContextSnapshot,
    pub daemon: DaemonSnapshot,
    /// The user turns the daemon last listed, for a rewind or fork picker.
    #[serde(default)]
    pub history: HistorySnapshot,
    /// The session's MCP servers and their resources, for `/mcp` and the
    /// `@` picker.
    #[serde(default)]
    pub mcp: McpSnapshot,
    /// The plugins the session runs with, as `SessionOpened`, `AttachAccepted`
    /// and `PluginList` last reported them. A client that builds its UI from
    /// plugins compares this set with the one its UI was built from.
    #[serde(default)]
    pub plugin_set: Vec<rb_schema::plugin::PluginInfo>,
    /// The session's project config, the bytes it ran, for the UI's own
    /// load.
    #[serde(default, skip_serializing)]
    pub project_config: Option<rb_schema::plugin::ProjectConfig>,
    /// The latest payload each plugin's daemon half sent, by plugin and name
    /// (`rb.emit`). The UI's Lua reads it as `state.plugins[plugin][name]`.
    /// The daemon sends the whole set again when a client opens or attaches
    /// to a session, so this holds what the session holds.
    #[serde(default)]
    pub plugins: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// The messages that wait for a turn, in admission order, as the daemon
    /// last listed them. Each is a steer, a queued message or an interrupt
    /// on its way.
    #[serde(default)]
    pub queue: Vec<QueuedInput>,
    /// The questions waiting for the user, oldest first: the session's and
    /// the daemon's own. An open or attach is answered with every one still
    /// waiting, so the list starts again from it.
    #[serde(default)]
    pub questions: Vec<rb_schema::question::Question>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChildObservation {
    pub observer_id: String,
    pub parent_session_id: String,
    pub child_session_id: String,
    pub ended: bool,
    pub initialized: bool,
    pub view: Box<SessionView>,
}

impl SessionView {
    pub fn begin_observation(&mut self, observer_id: String, child_session_id: String) {
        let Some(parent_session_id) = self.session_id.clone() else {
            return;
        };
        self.observation = Some(ChildObservation {
            observer_id,
            parent_session_id,
            child_session_id: child_session_id.clone(),
            ended: false,
            initialized: false,
            view: Box::new(SessionView {
                session_id: Some(child_session_id),
                ..Default::default()
            }),
        });
    }

    /// Mark a usage request before it is sent, so older pending replies cannot win.
    pub fn begin_provider_usage(&mut self, request_id: String) {
        self.provider_usage_request_id = Some(request_id);
        self.provider_usage_pending = true;
    }
}

/// The session's MCP servers, as the daemon last reported them.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpSnapshot {
    /// Sorted by name.
    pub servers: Vec<McpServerInfo>,
    /// What reading the server files found.
    pub problems: Vec<String>,
    pub resources: Vec<McpResourceInfo>,
}

impl McpSnapshot {
    /// Put `server` in place of the one of its name, or add it.
    pub fn upsert(&mut self, server: McpServerInfo) {
        match self.servers.iter_mut().find(|s| s.name == server.name) {
            Some(slot) => *slot = server,
            None => {
                self.servers.push(server);
                self.servers.sort_by(|a, b| a.name.cmp(&b.name));
            }
        }
    }
}

impl SessionView {
    /// Whether `session_id` is the session this view follows, or the view has
    /// not been told which one yet.
    fn is_session(&self, session_id: &str) -> bool {
        self.session_id
            .as_deref()
            .is_none_or(|own| own == session_id)
    }

    /// Apply what the daemon sent: a stream event as the events it stands
    /// for, in order, or a reply's or a push's event.
    pub fn apply(&mut self, incoming: crate::client::Incoming) -> anyhow::Result<()> {
        match incoming {
            crate::client::Incoming::Server(event) => reduce(self, event),
            crate::client::Incoming::Session(event) => event
                .to_server_events()
                .into_iter()
                .try_for_each(|event| reduce(self, event)),
        }
    }
}

/// The user turns of the session, as the daemon last listed them.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HistorySnapshot {
    /// What a rewind or fork of these turns must name.
    pub revision: u64,
    pub turns: Vec<TurnInfo>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProviderSnapshot {
    pub current: Option<String>,
    pub providers: Vec<ProviderInfo>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModelSnapshot {
    pub current: Option<String>,
    pub provider: Option<String>,
    pub models: Vec<String>,
    /// What the daemon's catalog knows of each of `models`, keyed as the list
    /// names them.
    #[serde(default)]
    pub details: std::collections::BTreeMap<String, rb_ipc::ModelDetail>,
    #[serde(default)]
    pub context_window: Option<u32>,
    /// The session's reasoning effort ("off", "low", ...), as the daemon
    /// reported it.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PermissionSnapshot {
    pub current_mode: Option<String>,
    pub modes: Vec<PermissionModeView>,
    /// The auto reviewer's provider circuit is open: calls that would be
    /// reviewed are the user's cards until the turn ends or a review
    /// succeeds. Reset by every turn boundary and mode change.
    #[serde(default)]
    pub auto_review_blocked: bool,
    /// A mode the session wants cannot run for want of a reviewer: the
    /// daemon's `ModeUnavailable`. It goes when the mode changes or the user
    /// sends a line (`rb-tui`'s submit).
    #[serde(default)]
    pub unavailable: Option<ModeUnavailableView>,
}

/// A mode that cannot run, and why (`ServerEvent::ModeUnavailable`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeUnavailableView {
    pub mode: String,
    pub label: String,
    /// The mode the session runs in meanwhile. `None`: a switch to `mode`
    /// was refused and the mode did not change.
    pub fallback: Option<String>,
    /// What the reviewer lacks: `provider`, `model`.
    pub missing: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PermissionModeView {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TranscriptSnapshot {
    /// The part of the session's transcript this client holds: its newest
    /// messages, then what the client added for itself (notices).
    pub messages: Vec<TranscriptMessage>,
    /// How many of the session's messages come before `messages`. An open,
    /// an attach and a rewind send the newest messages only; a client that
    /// needs more asks with `LoadTranscript`, and each page it gets goes in
    /// front of `messages`. 0 when the client holds the whole transcript.
    #[serde(default)]
    pub earlier: usize,
    /// Client-generated start notice message ids mapped to their child runs.
    /// Not part of the authoritative transcript or daemon protocol.
    #[serde(default)]
    pub child_start_notices: BTreeMap<String, ChildStartNotice>,
    pub streaming: StreamingSnapshot,
    /// Tool calls the auto reviewer is judging right now, by id. A call
    /// leaves the list when the batch settles it: its result arrives, it
    /// becomes an approval card, or the turn moves on.
    #[serde(default)]
    pub reviewing: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChildStartNotice {
    pub child_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StreamingSnapshot {
    pub text: String,
    pub thinking: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_summary: Option<String>,
    pub tool_uses: Vec<StreamingToolUseSnapshot>,
    /// Arrival-ordered live content. Aggregate fields above remain for callers
    /// that only need activity or totals. Tool indices are one-based for Lua.
    #[serde(default)]
    pub blocks: Vec<StreamingBlock>,
    pub waiting: bool,
    /// True while tool calls from the last assistant message are executing
    /// (between AssistantMessageFinished and the next AssistantMessageStart
    /// or TurnCancelled). Keeps is_agent_running() true so Esc/Ctrl-C can
    /// be caught during tool execution.
    pub tools_executing: bool,
    /// Foreground calls awaiting results. Unlike tools_executing, this does
    /// not include the subsequent silent provider request.
    #[serde(default)]
    pub pending_tools: Vec<String>,
    /// True while the daemon summarizes the conversation (between
    /// CompactionStarted and CompactionFinished or CompactionFailed). The
    /// spinner names the work instead of "Thinking".
    #[serde(default)]
    pub compacting: bool,
    /// The request failed for a transient reason and waits to be sent
    /// again. Set by `ProviderRetry`, cleared by the request's next event:
    /// its start, its first content, the turn's end, a cancel or an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryView>,
}

/// A request that waits to be sent again, as `ProviderRetry` reported it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryView {
    /// Which retry is next, counting from 1.
    pub attempt: u32,
    pub max_retries: u32,
    /// `rate_limited`, `overloaded`, `server` or `connection`.
    pub cause: rb_ipc::RetryCause,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub reason: String,
    pub delay_ms: u64,
    /// When the next attempt goes out, in milliseconds since the Unix epoch.
    pub retry_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamingBlock {
    Text {
        text: String,
    },
    Thinking {
        text: String,
    },
    /// Index into `StreamingSnapshot::tool_uses`, starting at one.
    ToolUse {
        index: usize,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StreamingToolUseSnapshot {
    pub id: String,
    pub name: String,
    pub args: String,
}

/// One directory of the session's workspace, as the panels see it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRootView {
    pub path: String,
    pub writable: bool,
    /// `cwd`, `added` or `project`.
    pub origin: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ApprovalSnapshot {
    /// The batch of approvals currently pending. Empty when no approvals active.
    pub batch: Vec<ApprovalRequestView>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ApprovalRequestView {
    /// What a standing answer to this card grants. A shell call offers the
    /// command's pattern (`command_prefix`: the program plus its subcommand
    /// words) when the arity table vouches for the line, the exact line
    /// (`exact_command`) otherwise. An answer that names no breadth in
    /// `ApprovalDecision::grant` gets the grant offered here; a client that
    /// wants another breadth says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<rb_schema::approval::ApprovalGrants>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub approval_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub args: serde_json::Value,
    pub reason: Option<String>,
    pub mode: Option<String>,
    pub matched_rules: Vec<String>,
    pub created_at: u64,
    /// Whether the transcript above the prompt shows a rendered preview
    /// (e.g. the edit_file diff) for this tool. Drives the approval
    /// card's honesty: when false, the card must not claim a diff is on
    /// screen. Defaults to false for older snapshots.
    #[serde(default)]
    pub has_preview: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<rb_schema::approval::ApprovalPreview>,
    /// The answers the card offers in place of approve once, session and
    /// always. Empty for an ordinary call.
    #[serde(default)]
    pub choices: Vec<rb_ipc::ApprovalChoiceOption>,
    /// The argument the user may edit before approving, when there is one.
    #[serde(default)]
    pub editable: Option<String>,
    /// The user edited the argument named in `editable`, and `args` holds
    /// their version, which the answer sends back.
    #[serde(default)]
    pub edited: bool,
    /// The approval is for a call an MCP client waits on, not for a turn
    /// the session paused. See [`rb_ipc::BatchApprovalItem::served`].
    #[serde(default)]
    pub served: bool,
    /// What the auto reviewer made of the call, as data the card renders.
    /// See [`rb_ipc::BatchApprovalItem::auto_review`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_review: Option<rb_schema::approval::AutoReviewSummary>,
}

/// What the session has spent. The rows are the daemon's ledger, asked for
/// with `CostReport` and extended by each response's usage event, so a view
/// that just attached shows the whole session and one that stayed open
/// follows it. The totals per model are the daemon's own sums.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CostSnapshot {
    #[serde(default)]
    pub turns: Vec<rb_schema::usage::ResponseSpend>,
    #[serde(default)]
    pub models: Vec<rb_schema::usage::ModelUsage>,
    #[serde(default)]
    pub session_cost: Option<f64>,
}

impl CostSnapshot {
    /// Add the row a response booked, newest last, holding at most the rows
    /// a cost view lists.
    pub fn push(&mut self, spend: rb_schema::usage::ResponseSpend) {
        self.turns.push(spend);
        let over = self
            .turns
            .len()
            .saturating_sub(rb_schema::usage::MAX_SPEND_ROWS);
        if over > 0 {
            self.turns.drain(..over);
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub last_context_tokens: u32,
    pub session_total_tokens: u32,
    pub last_input_tokens: u32,
    pub last_output_tokens: u32,
    pub last_cache_read_tokens: u32,
    pub last_cache_creation_tokens: u32,
    pub session_input_tokens: u32,
    pub session_output_tokens: u32,
    pub session_cache_read_tokens: u32,
    pub session_cache_creation_tokens: u32,
}

/// The session's clients and child agents, as the daemon last said. The
/// clients come from `ClientList` (every attach is answered with one) and
/// are kept by `ClientAttached`, `ClientDetached` and `ClientFocused`. The
/// children are the nested form of the run roster, rebuilt with each
/// `RunList`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LiveSnapshot {
    /// The id this client has among `clients`, once the daemon said it.
    pub you: Option<u64>,
    pub clients: Vec<rb_ipc::ClientInfo>,
    pub children: Vec<rb_ipc::LiveChild>,
}

impl LiveSnapshot {
    /// The client record `id`.
    pub fn client(&self, id: u64) -> Option<&rb_ipc::ClientInfo> {
        self.clients.iter().find(|client| client.id == id)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub active_count: usize,
    pub by_id: BTreeMap<String, serde_json::Value>,
}

/// Finished jobs the client keeps listed. The daemon retains the same number
/// per session (`MAX_RETAINED_FINISHED_JOBS`); the TUI cannot import it.
const FINISHED_JOBS_KEPT: usize = 32;

/// The session's background jobs, oldest first, as the daemon last said.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct JobsSnapshot {
    pub items: Vec<JobInfo>,
    /// Jobs in `items` that are still running.
    pub running_count: usize,
}

impl JobsSnapshot {
    /// Replace every job with the daemon's list.
    pub fn replace(&mut self, jobs: Vec<JobInfo>) {
        self.items = jobs;
        self.recount();
    }

    /// Add a job or update the one with the same id. Finished jobs past
    /// [`FINISHED_JOBS_KEPT`] go, oldest first: the daemon forgets them at the
    /// same point, so the list does not outgrow its own.
    pub fn upsert(&mut self, job: JobInfo) {
        match self.items.iter_mut().find(|j| j.id == job.id) {
            Some(slot) => *slot = job,
            None => self.items.push(job),
        }
        let mut excess = self
            .items
            .iter()
            .filter(|j| j.status.is_terminal())
            .count()
            .saturating_sub(FINISHED_JOBS_KEPT);
        self.items.retain(|j| {
            if excess > 0 && j.status.is_terminal() {
                excess -= 1;
                false
            } else {
                true
            }
        });
        self.recount();
    }

    /// The jobs in the order the jobs view lists them: running first, then
    /// the finished ones, each group newest first.
    pub fn display_order(&self) -> Vec<&JobInfo> {
        let mut jobs: Vec<&JobInfo> = self.items.iter().collect();
        jobs.sort_by(|a, b| {
            a.status
                .is_terminal()
                .cmp(&b.status.is_terminal())
                .then(b.started_at.cmp(&a.started_at))
        });
        jobs
    }

    fn recount(&mut self) {
        self.running_count = self
            .items
            .iter()
            .filter(|j| !j.status.is_terminal())
            .count();
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TeamSnapshot {
    pub by_id: BTreeMap<String, serde_json::Value>,
    pub messages: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PipelineSnapshot {
    pub active_count: usize,
    pub by_id: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SharedContextSnapshot {
    pub entries: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    pub connected: bool,
    pub status: String,
    /// The latest event of a daemon swap: what it waits for, or how it
    /// ended. A status segment and a parked call's block read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap: Option<rb_ipc::swap::SwapEvent>,
    /// What the daemon's update check found last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<rb_ipc::swap::UpdateEvent>,
    /// The daemon said it exits for a successor of this build. Cleared once
    /// the client reconnected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarting: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Incoming;
    use rb_ipc::ServerEvent;
    use rb_ipc::stream::{Event, SessionEvent};

    #[test]
    fn streaming_blocks_preserve_chronology_and_replay() {
        let events = vec![
            ServerEvent::AssistantMessageStart,
            ServerEvent::AssistantTextDelta {
                text: "Before".into(),
            },
            ServerEvent::AssistantTextDelta {
                text: " tool".into(),
            },
            ServerEvent::AssistantToolUseStart {
                id: "c1".into(),
                name: "read_file".into(),
            },
            ServerEvent::AssistantToolUseDelta {
                id: "c1".into(),
                partial_json: "{}".into(),
            },
            ServerEvent::AssistantTextDelta {
                text: "After".into(),
            },
            ServerEvent::AssistantThinkingDelta {
                text: "Reason".into(),
            },
            ServerEvent::AssistantTextDelta { text: "End".into() },
        ];
        let mut live = SessionView::default();
        for event in events.clone() {
            reduce(&mut live, event).unwrap();
        }
        let expected = serde_json::json!([
            {"type": "text", "text": "Before tool"},
            {"type": "tool_use", "index": 1},
            {"type": "text", "text": "After"},
            {"type": "thinking", "text": "Reason"},
            {"type": "text", "text": "End"}
        ]);
        assert_eq!(
            serde_json::to_value(&live.transcript.streaming.blocks).unwrap(),
            expected
        );
        assert_eq!(live.transcript.streaming.text, "Before toolAfterEnd");
        assert_eq!(live.transcript.streaming.tool_uses[0].args, "{}");
        // A fresh attach receives the retained in-flight events in order.
        let mut replay = SessionView::default();
        for event in events {
            reduce(&mut replay, event).unwrap();
        }
        assert_eq!(
            serde_json::to_value(&replay.transcript.streaming).unwrap(),
            serde_json::to_value(&live.transcript.streaming).unwrap()
        );
        reduce(&mut replay, ServerEvent::AssistantMessageStart).unwrap();
        assert!(replay.transcript.streaming.blocks.is_empty());
    }

    #[test]
    fn child_observation_rejects_stale_or_cross_session_events_and_preserves_parent() {
        let mut view = SessionView {
            session_id: Some("parent".into()),
            ..Default::default()
        };
        view.begin_observation("new".into(), "child".into());
        let event =
            |id: &str, parent: &str, child: &str, initial, ended| ServerEvent::ChildObservation {
                observer_id: id.into(),
                parent_session_id: parent.into(),
                child_session_id: child.into(),
                snapshot: initial,
                ended,
                earlier: 0,
                events: vec![ServerEvent::AssistantTextDelta {
                    text: "child delta".into(),
                }],
            };
        for (id, parent, child, initial) in [
            ("old", "parent", "child", true),
            ("new", "other", "child", true),
            ("new", "parent", "other", true),
            ("new", "parent", "child", false),
        ] {
            reduce(&mut view, event(id, parent, child, initial, false)).unwrap();
        }
        assert!(
            view.observation
                .as_ref()
                .unwrap()
                .view
                .transcript
                .streaming
                .text
                .is_empty()
        );
        reduce(&mut view, event("new", "parent", "child", true, false)).unwrap();
        reduce(
            &mut view,
            ServerEvent::AssistantTextDelta {
                text: "parent update".into(),
            },
        )
        .unwrap();
        assert_eq!(view.transcript.streaming.text, "parent update");
        assert_eq!(
            view.observation
                .as_ref()
                .unwrap()
                .view
                .transcript
                .streaming
                .text,
            "child delta"
        );
        reduce(&mut view, event("new", "parent", "child", false, true)).unwrap();
        reduce(&mut view, event("new", "parent", "child", false, false)).unwrap();
        assert_eq!(
            view.observation
                .as_ref()
                .unwrap()
                .view
                .transcript
                .streaming
                .text,
            "child deltachild delta"
        );
        view.observation = None;
        reduce(&mut view, event("new", "parent", "child", false, false)).unwrap();
        assert_eq!(view.transcript.streaming.text, "parent update");
    }

    /// A child's view keeps the child's own queue, apart from the parent's:
    /// what waits for the child's turn, and what it delivered.
    #[test]
    fn child_observation_keeps_the_childs_queue_apart_from_the_parents() {
        let mut view = SessionView {
            session_id: Some("parent".into()),
            ..Default::default()
        };
        view.begin_observation("watch".into(), "child".into());
        let waiting = rb_ipc::QueuedInput {
            client_msg_id: "m-1".into(),
            seq: 1,
            delivery: rb_ipc::Delivery::Queue,
            text: "and then this".into(),
            images: Vec::new(),
            from: "tui".into(),
        };
        let scoped = |events| ServerEvent::ChildObservation {
            observer_id: "watch".into(),
            parent_session_id: "parent".into(),
            child_session_id: "child".into(),
            snapshot: true,
            ended: false,
            earlier: 0,
            events,
        };
        reduce(
            &mut view,
            scoped(vec![ServerEvent::InputQueue {
                session_id: "child".into(),
                items: vec![waiting.clone()],
            }]),
        )
        .unwrap();
        let child = |view: &SessionView| view.observation.as_ref().unwrap().view.queue.clone();
        assert_eq!(child(&view), vec![waiting]);
        assert!(view.queue.is_empty(), "the parent's queue is its own");
        let mut delivered = scoped(vec![ServerEvent::InputDelivered {
            session_id: "child".into(),
            client_msg_id: "m-1".into(),
            seq: 1,
            delivery: rb_ipc::Delivery::Queue,
            starts_turn: true,
        }]);
        if let ServerEvent::ChildObservation { snapshot, .. } = &mut delivered {
            *snapshot = false;
        }
        reduce(&mut view, delivered).unwrap();
        assert!(child(&view).is_empty());
    }

    fn stream(seq: u64, event: Event) -> Incoming {
        Incoming::Session(SessionEvent {
            v: rb_ipc::EVENT_VERSION,
            seq,
            ts: None,
            session_id: "s1".into(),
            turn_id: None,
            parent_tool_use_id: None,
            event,
            wire: Default::default(),
        })
    }

    /// A program that reads protocol 2 keeps a view with the same reducer
    /// the TUI uses: stream events and server events alike.
    #[test]
    fn a_view_follows_the_stream_and_the_replies() {
        let mut view = SessionView::default();
        view.apply(Incoming::Server(ServerEvent::SessionOpened {
            earlier: 0,
            session_id: "s1".into(),
            messages: Vec::new(),
            permission_mode: "regular".into(),
            mode_stamp: None,
            usage_total: Default::default(),
            last_context_tokens: 0,
            session_cost: None,
            working_dir: None,
            provider: Some("p".into()),
            model: Some("m".into()),
            reasoning_effort: None,
            context_window: None,
            config_paths: Vec::new(),
            plugins: None,
            project: None,
        }))
        .unwrap();
        view.apply(stream(1, Event::AssistantStart)).unwrap();
        view.apply(stream(2, Event::TextDelta { text: "hel".into() }))
            .unwrap();
        assert_eq!(view.transcript.streaming.text, "hel");
        assert!(!view.transcript.streaming.waiting);
        view.apply(stream(
            3,
            Event::AssistantMessage {
                message: TranscriptMessage::assistant_text("hello"),
            },
        ))
        .unwrap();
        assert_eq!(view.session_id.as_deref(), Some("s1"));
        assert_eq!(view.transcript.messages.len(), 1);
        assert!(view.transcript.streaming.text.is_empty());
        assert_eq!(view.daemon.status, "ready");
    }
}
