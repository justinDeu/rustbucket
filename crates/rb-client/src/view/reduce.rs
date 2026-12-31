//! Server event reducer: transforms daemon events into session view updates.

use super::*;
use rb_ipc::ContentBlock;
use rb_ipc::{ServerEvent, WorkspaceRootOrigin};
use rb_schema::transcript::CommandStatus;
use std::collections::HashSet;

fn spawn_call_ids(message: &TranscriptMessage) -> impl Iterator<Item = &str> {
    message.content.iter().filter_map(|block| match block {
        ContentBlock::ToolUse { id, name, .. } if name == "spawn" => Some(id.as_str()),
        _ => None,
    })
}

impl TranscriptSnapshot {
    /// A start may precede its card in the view, for example while newer
    /// events arrive and the client is paging in earlier transcript messages.
    fn suppress_child_starts(&mut self, incoming: &[TranscriptMessage]) {
        if self.child_start_notices.is_empty() {
            return;
        }
        let calls: HashSet<_> = incoming.iter().flat_map(spawn_call_ids).collect();
        if calls.is_empty() {
            return;
        }
        let mut suppressed = HashSet::new();
        self.child_start_notices.retain(|id, notice| {
            if notice
                .parent_tool_use_id
                .as_deref()
                .is_some_and(|call| calls.contains(call))
            {
                suppressed.insert(id.clone());
                false
            } else {
                true
            }
        });
        if !suppressed.is_empty() {
            self.messages
                .retain(|message| !suppressed.contains(&message.id));
        }
    }
}

/// A command's answer for the transcript, for the Lua renderer of a
/// `command_notice` to draw.
fn command_notice(
    command: &str,
    status: rb_schema::transcript::CommandStatus,
    title: impl Into<String>,
    lines: Vec<String>,
    table: Vec<rb_schema::transcript::CommandRow>,
) -> rb_ipc::TranscriptMessage {
    rb_ipc::TranscriptMessage::new(
        rb_ipc::Role::System,
        vec![ContentBlock::CommandNotice {
            command: Some(command.to_string()),
            title: Some(title.into()),
            status: Some(status),
            lines,
            table,
            sections: Vec::new(),
        }],
    )
}

fn row(key: impl Into<String>, desc: impl Into<String>) -> rb_schema::transcript::CommandRow {
    rb_schema::transcript::CommandRow {
        key: key.into(),
        desc: desc.into(),
        current: false,
    }
}

/// What an approval event does to the cards on screen. A paused turn's batch
/// replaces the turn's cards and leaves the ones for calls an MCP client waits
/// on, which no turn event names. An event of such calls adds the ones not
/// shown yet and leaves the rest. A card belongs to one session, so cards of
/// another session go. Turn cards come first, because the card in front is
/// the turn's and the answer to a plan reads it.
fn merge_approvals(
    batch: &mut Vec<ApprovalRequestView>,
    session_id: &str,
    incoming: Vec<ApprovalRequestView>,
) {
    batch.retain(|card| card.session_id == session_id);
    let served_only = !incoming.is_empty() && incoming.iter().all(|card| card.served);
    if served_only {
        for card in incoming {
            if !batch
                .iter()
                .any(|shown| shown.approval_id == card.approval_id)
            {
                batch.push(card);
            }
        }
        return;
    }
    let kept: Vec<ApprovalRequestView> = batch
        .drain(..)
        .filter(|card| {
            card.served
                && !incoming
                    .iter()
                    .any(|new| new.approval_id == card.approval_id)
        })
        .collect();
    batch.extend(incoming);
    batch.extend(kept);
}

#[cfg(test)]
mod usage_tests {
    use super::*;
    use rb_schema::usage::ProviderUsage;

    fn reply(session: &str, id: &str, epoch: u64, state: ProviderUsage) -> ServerEvent {
        ServerEvent::ProviderUsageList {
            session_id: session.into(),
            request_id: id.into(),
            epoch,
            providers: BTreeMap::from([("account".into(), state)]),
        }
    }

    #[test]
    fn pending_refresh_rejects_older_reply_before_newer_arrives() {
        let mut view = SessionView {
            session_id: Some("one".into()),
            ..Default::default()
        };
        view.begin_provider_usage("first".into());
        view.begin_provider_usage("second".into());
        reduce(
            &mut view,
            reply("one", "first", 0, ProviderUsage::Unsupported),
        )
        .unwrap();
        assert!(view.provider_usage_pending);
        assert!(view.provider_usage.is_empty());
        reduce(&mut view, reply("one", "second", 0, ProviderUsage::Absent)).unwrap();
        assert!(!view.provider_usage_pending);
        assert_eq!(view.provider_usage["account"], ProviderUsage::Absent);
        assert_eq!(view.provider_usage_generation, 1);
    }

    #[test]
    fn usage_reply_is_session_scoped_and_serialized_for_lua() {
        let mut view = SessionView {
            session_id: Some("one".into()),
            ..Default::default()
        };
        view.begin_provider_usage("one".into());
        reduce(&mut view, reply("other", "one", 0, ProviderUsage::Absent)).unwrap();
        assert!(view.provider_usage.is_empty());
        reduce(&mut view, reply("one", "one", 0, ProviderUsage::Absent)).unwrap();
        assert_eq!(view.provider_usage_generation, 1);
        assert_eq!(
            serde_json::to_value(&view).unwrap()["provider_usage"]["account"]["state"],
            "absent"
        );
    }

    #[test]
    fn only_matching_failure_stops_the_pending_spinner() {
        let mut view = SessionView {
            session_id: Some("one".into()),
            ..Default::default()
        };
        view.begin_provider_usage("new".into());
        reduce(
            &mut view,
            ServerEvent::ProviderUsageFailed {
                session_id: "one".into(),
                request_id: "old".into(),
            },
        )
        .unwrap();
        assert!(view.provider_usage_pending);
        reduce(
            &mut view,
            ServerEvent::ProviderUsageFailed {
                session_id: "one".into(),
                request_id: "new".into(),
            },
        )
        .unwrap();
        assert!(!view.provider_usage_pending);
    }

    #[test]
    fn non_replayed_reconnect_resets_cached_epoch_and_pending_request() {
        let mut view = SessionView {
            session_id: Some("one".into()),
            ..Default::default()
        };
        view.begin_provider_usage("old-daemon".into());
        reduce(
            &mut view,
            reply("one", "old-daemon", 45, ProviderUsage::Absent),
        )
        .unwrap();
        reduce(
            &mut view,
            ServerEvent::Subscribed {
                earlier: 0,
                permission_mode: None,
                mode_stamp: None,
                session_id: "one".into(),
                is_input_owner: true,
                provider: None,
                model: None,
                reasoning_effort: None,
                replayed: false,
                transcript: vec![],
                last_seq: 0,
                plugins: None,
                project: None,
            },
        )
        .unwrap();
        assert!(view.provider_usage.is_empty());
        view.begin_provider_usage("new-daemon".into());
        reduce(
            &mut view,
            reply("one", "new-daemon", 0, ProviderUsage::Unsupported),
        )
        .unwrap();
        assert_eq!(view.provider_usage["account"], ProviderUsage::Unsupported);
    }

    #[test]
    fn switching_sessions_rejects_the_prior_sessions_pending_reply() {
        let mut view = SessionView {
            session_id: Some("one".into()),
            ..Default::default()
        };
        view.begin_provider_usage("prior".into());
        reduce(
            &mut view,
            ServerEvent::AttachAccepted {
                earlier: 0,
                permission_mode: None,
                mode_stamp: None,
                session_id: "two".into(),
                transcript: vec![],
                is_input_owner: true,
                provider: None,
                model: None,
                reasoning_effort: None,
                plugins: None,
                project: None,
            },
        )
        .unwrap();
        view.begin_provider_usage("current".into());
        reduce(&mut view, reply("one", "prior", 0, ProviderUsage::Absent)).unwrap();
        assert!(view.provider_usage_pending);
        assert!(view.provider_usage.is_empty());
        reduce(
            &mut view,
            reply("two", "current", 0, ProviderUsage::Unsupported),
        )
        .unwrap();
        assert_eq!(view.provider_usage["account"], ProviderUsage::Unsupported);
    }

    #[test]
    fn observed_mutation_invalidates_old_report_and_in_flight_query() {
        let mut view = SessionView {
            session_id: Some("one".into()),
            ..Default::default()
        };
        view.begin_provider_usage("old".into());
        reduce(
            &mut view,
            ServerEvent::ProviderUsageInvalidated { epoch: 1 },
        )
        .unwrap();
        reduce(&mut view, reply("one", "old", 0, ProviderUsage::Absent)).unwrap();
        assert!(view.provider_usage_pending);
        view.begin_provider_usage("new".into());
        reduce(
            &mut view,
            reply("one", "new", 1, ProviderUsage::Unsupported),
        )
        .unwrap();
        assert_eq!(view.provider_usage["account"], ProviderUsage::Unsupported);
    }
}

/// A legacy unversioned event can initialize a view, but cannot override a
/// stamped value. Different incarnations are adopted only on session snapshots:
/// ordinary updates from a prior socket cannot reclaim authority.
fn accept_mode(snapshot: &mut SessionView, stamp: Option<rb_ipc::ModeStamp>, open: bool) -> bool {
    match (&snapshot.mode_authority, &stamp) {
        (None, _) => {
            snapshot.mode_authority = stamp;
            true
        }
        (Some(_), None) => false,
        (Some(old), Some(new)) if old.incarnation != new.incarnation => {
            if open
                && !snapshot
                    .retired_mode_incarnations
                    .contains(&new.incarnation)
            {
                snapshot
                    .retired_mode_incarnations
                    .insert(old.incarnation.clone());
                snapshot.mode_authority = stamp;
                true
            } else {
                false
            }
        }
        (Some(old), Some(new)) if new.revision <= old.revision => false,
        _ => {
            snapshot.mode_authority = stamp;
            true
        }
    }
}

/// Establish the authority scope before comparing a session snapshot. Reattaching
/// the same session must retain newer revisions already delivered by the stream.
fn scope_mode(snapshot: &mut SessionView, session_id: &str) {
    if snapshot.session_id.as_deref() != Some(session_id)
        && snapshot.mode_authority_session.as_deref() != Some(session_id)
    {
        snapshot.mode_authority = None;
        snapshot.retired_mode_incarnations.clear();
        snapshot.permission.current_mode = None;
    }
    snapshot.mode_authority_session = Some(session_id.to_string());
}

fn attach_mode(
    snapshot: &mut SessionView,
    session_id: &str,
    mode: Option<String>,
    stamp: Option<rb_ipc::ModeStamp>,
) {
    scope_mode(snapshot, session_id);
    if let Some(mode) = mode
        && accept_mode(snapshot, stamp, true)
    {
        snapshot.permission.current_mode = Some(mode.clone());
        snapshot.status.mode = mode;
    }
}

/// Reduce a server event into the session view.
pub fn reduce(snapshot: &mut SessionView, event: ServerEvent) -> anyhow::Result<()> {
    match event {
        ServerEvent::ChildObservationRejected {
            observer_id,
            parent_session_id,
            child_session_id,
            ..
        } => {
            if snapshot.observation.as_ref().is_some_and(|o| {
                o.observer_id == observer_id
                    && o.parent_session_id == parent_session_id
                    && o.child_session_id == child_session_id
            }) {
                snapshot.observation = None;
            }
        }
        ServerEvent::ChildObservation {
            observer_id,
            parent_session_id,
            child_session_id,
            snapshot: initial,
            events,
            ended,
            earlier,
        } => {
            let Some(observation) = &mut snapshot.observation else {
                return Ok(());
            };
            if observation.observer_id != observer_id
                || observation.parent_session_id != parent_session_id
                || observation.child_session_id != child_session_id
                || observation.ended
                || snapshot.session_id.as_deref() != Some(&parent_session_id)
            {
                return Ok(());
            }
            if initial {
                if observation.initialized {
                    return Ok(());
                }
                observation.initialized = true;
                // A finished child's saved transcript: what comes before
                // the messages sent, which `LoadTranscript` pages in.
                observation.view.transcript.earlier = earlier;
            } else if !observation.initialized && !ended {
                return Ok(());
            }
            for event in events {
                // The child's view takes its transcript, its stream and its
                // queue. The approvals of the tree come on the top-level
                // session's own stream, and its view shows them.
                if matches!(
                    event,
                    ServerEvent::MessageAdded { .. }
                        | ServerEvent::InputQueue { .. }
                        | ServerEvent::InputDelivered { .. }
                        | ServerEvent::AssistantMessageStart
                        | ServerEvent::AssistantTextDelta { .. }
                        | ServerEvent::AssistantThinkingDelta { .. }
                        | ServerEvent::AssistantThinkingSummary { .. }
                        | ServerEvent::AssistantToolUseStart { .. }
                        | ServerEvent::AssistantToolUseDelta { .. }
                        | ServerEvent::AssistantToolUseStop { .. }
                        | ServerEvent::AssistantMessageFinished { .. }
                        | ServerEvent::CompactionStarted { .. }
                        | ServerEvent::CompactionFinished { .. }
                        | ServerEvent::CompactionFailed { .. }
                ) {
                    reduce(&mut observation.view, event)?;
                }
            }
            observation.ended = ended;
        }
        ServerEvent::SessionOpened {
            session_id,
            messages,
            earlier,
            permission_mode,
            mode_stamp,
            usage_total,
            last_context_tokens,
            session_cost: _,
            working_dir,
            provider,
            model,
            reasoning_effort,
            context_window,
            config_paths: _,
            plugins,
            project,
        } => {
            scope_mode(snapshot, &session_id);
            snapshot.session_id = Some(session_id);
            snapshot.project_config = project;
            let mode_ok = accept_mode(snapshot, mode_stamp, true);
            snapshot.provider_usage.clear();
            snapshot.provider_usage_request_id = None;
            snapshot.provider_usage_pending = false;
            snapshot.provider_usage_epoch = 0;
            snapshot.provider_usage_generation = 0;
            snapshot.cost = Default::default();
            snapshot.plugin_set = plugins.unwrap_or_default();
            snapshot.plugins.clear();
            snapshot.working_dir = working_dir;
            if mode_ok {
                snapshot.permission.current_mode = Some(permission_mode);
            }
            snapshot.transcript.child_start_notices.clear();
            snapshot.transcript.messages = messages;
            snapshot.transcript.earlier = earlier;
            snapshot.usage.last_context_tokens = last_context_tokens;
            snapshot.usage.session_total_tokens = usage_total.total_tokens();
            snapshot.usage.session_input_tokens = usage_total.input_tokens;
            snapshot.usage.session_output_tokens = usage_total.output_tokens;
            snapshot.usage.session_cache_read_tokens = usage_total.cache_read_tokens.unwrap_or(0);
            snapshot.usage.session_cache_creation_tokens =
                usage_total.cache_creation_tokens.unwrap_or(0);
            snapshot.daemon.connected = true;
            snapshot.daemon.status = "ready".into();
            if let Some(p) = provider {
                snapshot.provider.current = Some(p);
            }
            if let Some(m) = model {
                snapshot.model.current = Some(m);
            }
            snapshot.model.reasoning_effort = reasoning_effort.map(|e| e.to_string());
            snapshot.model.context_window = context_window;
            snapshot.runs = RunSnapshot::default();
            snapshot.live = Default::default();
            snapshot.jobs = JobsSnapshot::default();
            snapshot.mcp = McpSnapshot::default();
            snapshot.queue = Vec::new();
            snapshot.questions.clear();
            // The daemon answers the open with the new session's status.
            snapshot.status = StatusSnapshot::default();
            snapshot.permission.unavailable = None;
            if snapshot.mode_authority.is_some()
                && let Some(mode) = &snapshot.permission.current_mode
            {
                snapshot.status.mode = mode.clone();
            }
        }

        ServerEvent::StatusChanged { mut status } => {
            if snapshot.mode_authority.is_some()
                && let Some(mode) = &snapshot.permission.current_mode
            {
                status.mode = mode.clone();
            }
            snapshot.status = status;
        }

        // A session closed in the background (the picker deleting a session
        // this daemon still had open) is not this view's session.
        ServerEvent::SessionClosed { session_id } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str()) {
                snapshot.daemon.status = "session closed".into();
            }
        }

        // These answer a command the user typed, and the status line is not
        // always showing, so they go into the transcript as well.
        ServerEvent::SessionRenamed { title, .. } => {
            snapshot.daemon.status = format!("renamed: {title}");
            snapshot.transcript.messages.push(command_notice(
                "/rename",
                CommandStatus::Ok,
                "Session renamed",
                vec![title.clone()],
                Vec::new(),
            ));
        }

        ServerEvent::SessionDeleted { .. } => {
            snapshot.daemon.status = "session deleted".into();
        }

        ServerEvent::SessionExported { path, .. } => {
            snapshot.daemon.status = format!("exported to {path}");
            snapshot.transcript.messages.push(command_notice(
                "/export",
                CommandStatus::Ok,
                "Session exported",
                vec![path.clone()],
                Vec::new(),
            ));
        }

        ServerEvent::SessionList { sessions } => {
            let lines: Vec<String> = sessions
                .iter()
                .map(|s| format!("  {} | msgs: {}", s.id, s.message_count))
                .collect();
            let msg =
                rb_ipc::TranscriptMessage::system_text(format!("sessions:\n{}", lines.join("\n")));
            snapshot.transcript.messages.push(msg);
        }

        ServerEvent::MessageAdded { message } => {
            for block in &message.content {
                if let ContentBlock::ToolResult { tool_use_id, .. } = block {
                    snapshot
                        .transcript
                        .streaming
                        .pending_tools
                        .retain(|id| id != tool_use_id);
                    snapshot.transcript.reviewing.retain(|id| id != tool_use_id);
                }
            }
            snapshot
                .transcript
                .suppress_child_starts(std::slice::from_ref(&message));
            snapshot.transcript.messages.push(message);
            snapshot.daemon.status = "ready".into();
        }

        // The auto reviewer starts judging a call; its row says so until the
        // batch settles it with a result, a card or a denial.
        ServerEvent::ToolReviewStarted { tool_use_id } => {
            if !snapshot.transcript.reviewing.contains(&tool_use_id) {
                snapshot.transcript.reviewing.push(tool_use_id);
            }
        }

        // The reviewer's provider circuit opened or closed. The circuit is
        // the session's, but the flag clears at a turn boundary or a mode
        // change: the daemon says so again in the next run that keeps a call
        // from the reviewer.
        ServerEvent::AutoReviewCircuit { open } => {
            snapshot.permission.auto_review_blocked = open;
        }

        // What the auto reviewer tells the owner: a line of the transcript,
        // worded from the typed notice, in the tone the approval card gives
        // the same outcome: a review that failed every attempt as an error,
        // the pause as a warning, the resumption as done.
        ServerEvent::AutoReviewNotice { notice } => {
            let status = match notice {
                rb_schema::event::AutoReviewNotice::Failed { .. } => CommandStatus::Err,
                rb_schema::event::AutoReviewNotice::Paused { .. } => CommandStatus::Warn,
                rb_schema::event::AutoReviewNotice::Resumed => CommandStatus::Ok,
            };
            snapshot
                .transcript
                .messages
                .push(rb_ipc::TranscriptMessage::new(
                    rb_ipc::Role::System,
                    vec![ContentBlock::CommandNotice {
                        command: None,
                        title: Some("auto review".into()),
                        status: Some(status),
                        lines: vec![notice.text()],
                        table: Vec::new(),
                        sections: Vec::new(),
                    }],
                ));
        }

        // A request waits to be sent again. The wait shows until the
        // request's next event: a start resets the streaming state, the
        // content events below clear it, and so do the turn's end, a cancel
        // and an error.
        ServerEvent::ProviderRetry {
            attempt,
            max_retries,
            cause,
            status,
            reason,
            delay_ms,
            retry_at,
        } => {
            snapshot.transcript.streaming.retry = Some(RetryView {
                attempt,
                max_retries,
                cause,
                status,
                reason,
                delay_ms,
                retry_at,
            });
        }

        // The live tail of a running call is display only, and a client
        // that draws it keeps it itself.
        ServerEvent::ToolOutputDelta { .. } => {}

        ServerEvent::JobUpdated { job, .. } => {
            snapshot.jobs.upsert(job);
        }

        ServerEvent::JobList { jobs, .. } => {
            snapshot.jobs.replace(jobs);
        }

        ServerEvent::McpServers {
            servers, problems, ..
        } => {
            snapshot.mcp.servers = servers;
            snapshot.mcp.problems = problems;
        }

        ServerEvent::McpServerStatus { server, .. } => {
            snapshot.mcp.upsert(server);
        }

        ServerEvent::McpResources { resources, .. } => {
            snapshot.mcp.resources = resources;
        }

        // A sign-in the user started: the link goes into the transcript,
        // where it can be clicked or copied.
        ServerEvent::McpAuthUrl { server, url, .. } => {
            snapshot
                .transcript
                .messages
                .push(rb_ipc::TranscriptMessage::system_text(format!(
                    "Sign in to MCP server {server}: open {url}\nIf the browser cannot reach \
                     this machine, paste the address it ends on with /mcp callback {server} <url>"
                )));
        }

        ServerEvent::AssistantMessageStart => {
            snapshot.transcript.streaming = StreamingSnapshot::default();
            snapshot.transcript.reviewing.clear();
            snapshot.transcript.streaming.waiting = true;
            snapshot.daemon.status = "streaming".into();
        }

        ServerEvent::AssistantTextDelta { text } => {
            snapshot.transcript.streaming.waiting = false;
            snapshot.transcript.streaming.retry = None;
            snapshot.transcript.streaming.text.push_str(&text);
            if !text.is_empty() {
                let blocks = &mut snapshot.transcript.streaming.blocks;
                if let Some(StreamingBlock::Text { text: tail }) = blocks.last_mut() {
                    tail.push_str(&text);
                } else {
                    blocks.push(StreamingBlock::Text { text });
                }
            }
        }

        ServerEvent::AssistantThinkingSummary { text } => {
            let stream = &mut snapshot.transcript.streaming;
            if matches!(stream.blocks.last(), Some(StreamingBlock::Thinking { .. })) {
                stream.thinking_summary = Some(text);
            }
        }
        ServerEvent::AssistantThinkingDelta { text } => {
            snapshot.transcript.streaming.waiting = false;
            snapshot.transcript.streaming.retry = None;
            snapshot.transcript.streaming.thinking.push_str(&text);
            if !text.is_empty() {
                let blocks = &mut snapshot.transcript.streaming.blocks;
                if let Some(StreamingBlock::Thinking { text: tail }) = blocks.last_mut() {
                    tail.push_str(&text);
                } else {
                    snapshot.transcript.streaming.thinking_summary = None;
                    blocks.push(StreamingBlock::Thinking { text });
                }
            }
        }

        ServerEvent::AssistantToolUseStart { id, name } => {
            snapshot.transcript.streaming.waiting = false;
            snapshot.transcript.streaming.retry = None;
            snapshot
                .transcript
                .streaming
                .tool_uses
                .push(StreamingToolUseSnapshot {
                    id,
                    name,
                    args: String::new(),
                });
            let index = snapshot.transcript.streaming.tool_uses.len();
            snapshot
                .transcript
                .streaming
                .blocks
                .push(StreamingBlock::ToolUse { index });
        }

        ServerEvent::AssistantToolUseDelta { id, partial_json } => {
            if let Some(entry) = snapshot
                .transcript
                .streaming
                .tool_uses
                .iter_mut()
                .find(|t| t.id == id)
            {
                entry.args.push_str(&partial_json);
            }
        }

        ServerEvent::AssistantToolUseStop { .. } => {}

        ServerEvent::AssistantMessageFinished { message } => {
            let has_tool_uses = message
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
            let pending_tools = message
                .content
                .iter()
                .filter_map(|block| {
                    if let ContentBlock::ToolUse { id, .. } = block {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect();
            snapshot.transcript.streaming = StreamingSnapshot::default();
            snapshot
                .transcript
                .suppress_child_starts(std::slice::from_ref(&message));
            snapshot.transcript.messages.push(message);
            if has_tool_uses {
                snapshot.transcript.streaming.tools_executing = true;
                snapshot.transcript.streaming.pending_tools = pending_tools;
                snapshot.daemon.status = "running tools\u{2026}".into();
            } else {
                snapshot.daemon.status = "ready".into();
            }
        }

        ServerEvent::UsageUpdated {
            turn,
            session_total,
            last_context_tokens,
            session_cost,
            spend,
            ..
        } => {
            snapshot.usage.last_context_tokens = last_context_tokens;
            snapshot.usage.session_total_tokens = session_total.total_tokens();
            snapshot.usage.last_input_tokens = turn.input_tokens;
            snapshot.usage.last_output_tokens = turn.output_tokens;
            snapshot.usage.last_cache_read_tokens = turn.cache_read_tokens.unwrap_or(0);
            snapshot.usage.last_cache_creation_tokens = turn.cache_creation_tokens.unwrap_or(0);
            snapshot.usage.session_input_tokens = session_total.input_tokens;
            snapshot.usage.session_output_tokens = session_total.output_tokens;
            snapshot.usage.session_cache_read_tokens = session_total.cache_read_tokens.unwrap_or(0);
            snapshot.usage.session_cache_creation_tokens =
                session_total.cache_creation_tokens.unwrap_or(0);
            snapshot.cost.session_cost = session_cost;
            if let Some(spend) = spend {
                snapshot.cost.push(spend);
            }
        }

        ServerEvent::CostReport {
            turns,
            models,
            session_cost,
            ..
        } => {
            snapshot.cost.turns = turns;
            snapshot.cost.models = models;
            snapshot.cost.session_cost = session_cost;
        }

        ServerEvent::CompactionStarted { .. } => {
            // The spinner stays up while the summary is written, and input
            // typed meanwhile queues as it does during a turn.
            snapshot.transcript.streaming.waiting = true;
            snapshot.transcript.streaming.compacting = true;
            snapshot.daemon.status = "compacting conversation\u{2026}".into();
        }

        ServerEvent::CompactionFinished {
            trigger,
            message,
            last_context_tokens,
        } => {
            snapshot.transcript.messages.push(message);
            snapshot.usage.last_context_tokens = last_context_tokens;
            snapshot.transcript.streaming.compacting = false;
            // An automatic compaction runs inside a turn that goes on to
            // the model; only `/compact` ends here.
            if trigger == rb_ipc::CompactionTrigger::Manual {
                snapshot.transcript.streaming.waiting = false;
                snapshot.daemon.status = "ready".into();
            } else {
                snapshot.daemon.status = "streaming".into();
            }
        }

        ServerEvent::CompactionFailed { trigger, error } => {
            snapshot.transcript.streaming.compacting = false;
            // Only `/compact` is over here, and a cancel ends the turn too.
            // Otherwise an automatic compaction ran inside a turn that goes
            // on to the model without the summary.
            if trigger == rb_ipc::CompactionTrigger::Manual || error == "cancelled" {
                snapshot.transcript.streaming.waiting = false;
                snapshot.daemon.status = "ready".into();
            } else {
                snapshot.daemon.status = "streaming".into();
            }
            let note = if error == "cancelled" {
                "compaction cancelled".to_string()
            } else {
                format!("error: compaction failed: {error}")
            };
            snapshot
                .transcript
                .messages
                .push(rb_ipc::TranscriptMessage::system_text(note));
        }

        // The windows reach the view in the status that follows.
        ServerEvent::SubscriptionUsageUpdated { .. } => {}

        ServerEvent::ProviderUsageList {
            session_id,
            request_id,
            epoch,
            providers,
        } => {
            if snapshot.session_id.as_deref() == Some(&session_id)
                && snapshot.provider_usage_pending
                && snapshot.provider_usage_request_id.as_deref() == Some(&request_id)
                && epoch >= snapshot.provider_usage_epoch
            {
                snapshot.provider_usage_epoch = epoch;
                snapshot.provider_usage_pending = false;
                snapshot.provider_usage = providers;
                snapshot.provider_usage_generation += 1;
            }
        }
        ServerEvent::ProviderUsageFailed {
            session_id,
            request_id,
        } => {
            if snapshot.session_id.as_deref() == Some(&session_id)
                && snapshot.provider_usage_request_id.as_deref() == Some(&request_id)
            {
                snapshot.provider_usage_pending = false;
            }
        }
        ServerEvent::ProviderUsageInvalidated { epoch } => {
            if epoch > snapshot.provider_usage_epoch {
                snapshot.provider_usage_epoch = epoch;
                snapshot.provider_usage.clear();
                // A mutation invalidates the cached report but does not initiate a request.
            }
        }
        ServerEvent::ProviderList { providers, current } => {
            // Cache only; the list surfaces via inline autocomplete, not chat.
            snapshot.provider.current = Some(current);
            snapshot.provider.providers = providers;
        }

        ServerEvent::ProviderLoginUrl { .. }
        | ServerEvent::ProviderLoginResult { .. }
        | ServerEvent::ProviderVerificationDone => {
            // Handled by the runtime layer (updates the provider picker) and
            // intercepted before reduce; no snapshot state to mutate here.
        }

        ServerEvent::ProviderChanged {
            provider,
            model,
            context_window,
        } => {
            // Display-only transcript notice so every switch is visible,
            // regardless of what triggered it (float pick, /model arg,
            // registration activation). Does not round-trip to the daemon.
            snapshot.transcript.messages.push(command_notice(
                "/model",
                CommandStatus::Ok,
                "Model switched",
                vec![format!("{provider}/{model}")],
                Vec::new(),
            ));
            snapshot.provider.current = Some(provider.clone());
            snapshot.model.current = Some(model);
            snapshot.model.context_window = context_window;
            snapshot.daemon.status = format!(
                "provider: {}",
                snapshot.provider.current.as_deref().unwrap_or(&provider)
            );
        }

        ServerEvent::ModelList {
            provider,
            models,
            current,
            context_window,
            details,
            ..
        } => {
            // An empty aggregated ("all") list means no providers are
            // registered yet (issue #82/#83) — surface a hint pointing at
            // /providers, since /model has nothing to offer until then.
            if provider == "all" && models.is_empty() {
                snapshot.daemon.status =
                    "No registered providers. Open /providers to register one.".to_string();
            }
            // Cache only; the list surfaces via inline autocomplete, not chat.
            snapshot.model.provider = Some(provider);
            snapshot.model.models = models;
            snapshot.model.details = details;
            snapshot.model.current = Some(current);
            snapshot.model.context_window = context_window;
        }

        ServerEvent::ModelChanged {
            model,
            context_window,
        } => {
            // ModelChanged carries only the model; prefix with the active
            // provider so the notice matches the ProviderChanged format.
            // Display-only, like ProviderChanged above.
            let name = match snapshot.provider.current.as_deref() {
                Some(provider) => format!("{provider}/{model}"),
                None => model.clone(),
            };
            snapshot.transcript.messages.push(command_notice(
                "/model",
                CommandStatus::Ok,
                "Model switched",
                vec![name],
                Vec::new(),
            ));
            snapshot.model.current = Some(model);
            snapshot.model.context_window = context_window;
        }

        ServerEvent::ReasoningEffortChanged { effort } => {
            snapshot.model.reasoning_effort = Some(effort.to_string());
        }

        ServerEvent::PermissionModeList { modes, current, .. } => {
            // Cache only; the list surfaces via inline autocomplete, not chat.
            snapshot.permission.modes = modes
                .into_iter()
                .map(|m| PermissionModeView {
                    name: m.name,
                    label: m.label,
                    description: m.description,
                })
                .collect();
            if snapshot.mode_authority.is_none() {
                snapshot.permission.current_mode = Some(current);
            }
        }

        ServerEvent::PermissionModeChanged {
            mode,
            session_id,
            mode_stamp,
        } => {
            if session_id.as_ref().is_none_or(|id| {
                snapshot.session_id.as_ref() == Some(id) || snapshot.session_id.is_none()
            }) && accept_mode(snapshot, mode_stamp, false)
            {
                if snapshot.session_id.is_none() {
                    snapshot.mode_authority_session = session_id;
                }
                snapshot.permission.current_mode = Some(mode.clone());
                snapshot.permission.auto_review_blocked = false;
                snapshot.permission.unavailable = None;
                snapshot.status.mode = mode.clone();
                snapshot.daemon.status = format!("permission mode: {mode}");
            }
        }

        // The answer of `/settings`, which its window reads.
        ServerEvent::Settings { .. } => {}

        ServerEvent::ModeUnavailable {
            session_id,
            mode,
            label,
            fallback,
            missing,
        } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str()) {
                snapshot.permission.unavailable = Some(ModeUnavailableView {
                    mode,
                    label,
                    fallback,
                    missing,
                });
            }
        }

        ServerEvent::PermissionsReloaded {
            session_id,
            mode,
            mode_stamp,
            config_paths,
        } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str())
                && accept_mode(snapshot, mode_stamp, false)
            {
                if snapshot
                    .permission
                    .unavailable
                    .as_ref()
                    .is_some_and(|wanted| wanted.mode == mode)
                {
                    snapshot.permission.unavailable = None;
                }
                snapshot.permission.current_mode = Some(mode.clone());
                snapshot.status.mode = mode.clone();
                snapshot.daemon.status = format!("permissions reloaded (mode: {mode})");
                // The result of `/reload`. Problems the reload found follow
                // as the daemon's own notices, right below.
                snapshot.transcript.messages.push(command_notice(
                    "/reload",
                    CommandStatus::Ok,
                    "Reloaded config, plugins and permissions",
                    vec![format!("permission mode: {mode}")],
                    config_paths
                        .into_iter()
                        .map(|path| row("config", path))
                        .collect(),
                ));
            }
        }

        ServerEvent::WorkspaceRoots { roots, notice, .. } => {
            snapshot.workspace_roots = roots
                .into_iter()
                .map(|root| WorkspaceRootView {
                    path: root.path,
                    writable: root.writable,
                    origin: match root.origin {
                        WorkspaceRootOrigin::Cwd => "cwd",
                        WorkspaceRootOrigin::Added => "added",
                        WorkspaceRootOrigin::Project => "project",
                    }
                    .to_string(),
                })
                .collect();
            if let Some(notice) = notice {
                // A one-line notice is the answer of an add. A listing has
                // the roots for its table.
                let message = if notice.contains('\n') {
                    command_notice(
                        "/add-dir",
                        CommandStatus::Info,
                        "Workspace directories",
                        Vec::new(),
                        snapshot
                            .workspace_roots
                            .iter()
                            .map(|root| {
                                row(
                                    root.path.clone(),
                                    format!(
                                        "{} \u{b7} {}",
                                        root.origin,
                                        if root.writable {
                                            "read-write"
                                        } else {
                                            "read-only"
                                        }
                                    ),
                                )
                            })
                            .collect(),
                    )
                } else {
                    command_notice(
                        "/add-dir",
                        CommandStatus::Ok,
                        notice,
                        Vec::new(),
                        Vec::new(),
                    )
                };
                snapshot.transcript.messages.push(message);
            }
        }

        ServerEvent::ToolExecuted { tool, .. } => {
            snapshot.daemon.status = format!("tool ran: {tool}");
        }

        ServerEvent::ToolError { tool, error, .. } => {
            snapshot.daemon.status = format!("tool error ({tool}): {error}");
        }

        ServerEvent::BatchApprovalRequested {
            session_id, items, ..
        } => {
            let incoming: Vec<ApprovalRequestView> = items
                .into_iter()
                .map(|item| ApprovalRequestView {
                    approval_id: item.approval_id,
                    session_id: session_id.clone(),
                    tool_name: item.tool_name,
                    args: item.args,
                    reason: if item.reason.is_empty() {
                        None
                    } else {
                        Some(item.reason)
                    },
                    mode: if item.mode.is_empty() {
                        None
                    } else {
                        Some(item.mode)
                    },
                    matched_rules: item.matched_rules,
                    grants: item.grants,
                    created_at: 0,
                    cwd: item.cwd,
                    has_preview: item.has_preview,
                    preview: item.preview,
                    choices: item.choices,
                    editable: item.editable,
                    edited: false,
                    served: item.served,
                    auto_review: item.auto_review,
                })
                .collect();
            merge_approvals(&mut snapshot.approval.batch, &session_id, incoming);
            // The batch settled into cards: nothing of it is under review.
            snapshot.transcript.reviewing.clear();
            snapshot.daemon.status = "approval required".into();
        }

        ServerEvent::BatchApprovalResolved {
            session_id,
            approval_ids,
        } => {
            snapshot.approval.batch.retain(|card| {
                card.session_id != session_id || !approval_ids.contains(&card.approval_id)
            });
        }

        ServerEvent::TurnCancelled { .. } => {
            snapshot.transcript.streaming = StreamingSnapshot::default();
            snapshot.transcript.reviewing.clear();
            snapshot.permission.auto_review_blocked = false;
            snapshot.daemon.status = "request cancelled".into();
        }

        ServerEvent::TurnReady { .. } => {
            // The daemon has freed the active_turns slot for this session.
            snapshot.transcript.streaming = StreamingSnapshot::default();
            snapshot.transcript.reviewing.clear();
            snapshot.permission.auto_review_blocked = false;
        }

        // A receipt changes nothing the view shows. A UI that wants to say
        // something about it listens for the event.
        ServerEvent::ChildSteerReceipt { .. } => {}
        ServerEvent::Info { message } => {
            snapshot.daemon.status = message;
        }

        // A script's line (`rb.notify`): the status line says who asked,
        // unless the user's own file did. The UI's Lua may draw it better.
        ServerEvent::PluginNotice {
            source,
            title,
            text,
            level,
            ..
        } => {
            let mut line = String::new();
            if source != "user" {
                line.push_str(&format!("{source}: "));
            }
            match level {
                rb_ipc::NoticeLevel::Info => {}
                rb_ipc::NoticeLevel::Warn => line.push_str("warning: "),
                rb_ipc::NoticeLevel::Error => line.push_str("error: "),
            }
            if let Some(title) = title {
                line.push_str(&format!("{title}: "));
            }
            line.push_str(&text);
            snapshot.daemon.status = line;
        }

        ServerEvent::Error { message, .. } => {
            let msg = rb_ipc::TranscriptMessage::system_text(format!("error: {message}"));
            snapshot.transcript.messages.push(msg);
            // An error ends/interrupts the turn. Reset streaming so the
            // in-progress indicators (waiting / tools_executing) clear; otherwise
            // a failure during post-tool inference would leave tools_executing
            // set, stranding the "thinking" spinner and is_agent_running().
            snapshot.transcript.streaming = StreamingSnapshot::default();
            snapshot.transcript.reviewing.clear();
            snapshot.permission.auto_review_blocked = false;
            snapshot.daemon.status = "error (see transcript)".into();
        }

        // Older messages go in front of what the client holds, when they end
        // where it begins. A page that answers a request made before a
        // rewind or a reattach replaced the transcript is stale and dropped.
        // A page of the child on show goes to its view.
        ServerEvent::TranscriptPage { ref session_id, .. }
            if snapshot
                .observation
                .as_ref()
                .is_some_and(|o| o.child_session_id == *session_id) =>
        {
            if let Some(observation) = &mut snapshot.observation {
                reduce(&mut observation.view, event)?;
            }
        }
        ServerEvent::TranscriptPage {
            session_id,
            before,
            messages,
            earlier,
            missing,
        } => {
            let transcript = &mut snapshot.transcript;
            if !missing
                && snapshot.session_id.as_deref() == Some(session_id.as_str())
                && transcript.messages.first().map(|m| m.id.as_str()) == Some(before.as_str())
                && earlier + messages.len() == transcript.earlier
            {
                transcript.suppress_child_starts(&messages);
                transcript.messages.splice(0..0, messages);
                transcript.earlier = earlier;
            }
        }

        // The search window consumes these excerpts. Do not retain them
        // in the session snapshot or the transcript.
        ServerEvent::SessionSearchResults { .. } => {}

        ServerEvent::TurnList {
            session_id,
            revision,
            turns,
            ..
        } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str()) {
                snapshot.history = HistorySnapshot { revision, turns };
            }
        }

        // The daemon's whole new state: nothing is worked out from what the
        // client already holds.
        ServerEvent::SessionRewound {
            session_id,
            revision,
            removed_messages,
            messages,
            earlier,
            permission_mode,
            mode_stamp,
            usage_total,
            last_context_tokens,
            session_cost: _,
            provider,
            model,
            reasoning_effort,
            context_window,
            code,
            notice,
        } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str()) {
                snapshot.transcript.child_start_notices.clear();
                snapshot.transcript.messages = messages;
                snapshot.transcript.earlier = earlier;
                snapshot.transcript.streaming = StreamingSnapshot::default();
                snapshot.transcript.reviewing.clear();
                if accept_mode(snapshot, mode_stamp, false) {
                    snapshot.status.mode = permission_mode.clone();
                    snapshot.permission.current_mode = Some(permission_mode);
                }
                snapshot.usage.last_context_tokens = last_context_tokens;
                snapshot.usage.session_total_tokens = usage_total.total_tokens();
                snapshot.usage.session_input_tokens = usage_total.input_tokens;
                snapshot.usage.session_output_tokens = usage_total.output_tokens;
                snapshot.usage.session_cache_read_tokens =
                    usage_total.cache_read_tokens.unwrap_or(0);
                snapshot.usage.session_cache_creation_tokens =
                    usage_total.cache_creation_tokens.unwrap_or(0);
                snapshot.provider.current = Some(provider);
                snapshot.model.current = Some(model);
                snapshot.model.reasoning_effort = reasoning_effort.map(|e| e.to_string());
                snapshot.model.context_window = context_window;
                snapshot.history = HistorySnapshot {
                    revision,
                    turns: Vec::new(),
                };
                // Display only, and a rewind is not an undo of everything,
                // which the line says.
                let mut lines = String::new();
                if removed_messages > 0 {
                    lines.push_str(&format!(
                        "conversation rewound: {removed_messages} message{} removed.",
                        if removed_messages == 1 { "" } else { "s" }
                    ));
                }
                match code {
                    Some(restore) => {
                        if !restore.restored.is_empty()
                            || !restore.removed.is_empty()
                            || !restore.skipped.is_empty()
                        {
                            if !lines.is_empty() {
                                lines.push(' ');
                            }
                            lines.push_str(&format!(
                                "files restored: {} restored, {} removed, {} skipped",
                                restore.restored.len(),
                                restore.removed.len(),
                                restore.skipped.len()
                            ));
                            for skipped in &restore.skipped {
                                lines
                                    .push_str(&format!("\n  {}: {}", skipped.path, skipped.reason));
                            }
                        } else if lines.is_empty() {
                            lines.push_str(
                                "workspace files restored: the workspace already matched.",
                            );
                        } else {
                            lines.push_str(" The workspace files already matched.");
                        }
                        // A restore is not snapshotted as a turn is, so this
                        // line is the only place the way back is named.
                        lines.push_str("\n/redo puts the files back as they were.");
                    }
                    None => {
                        if !lines.is_empty() {
                            lines.push_str(" Files and shell effects were not undone.");
                        }
                    }
                }
                if let Some(notice) = notice {
                    if !lines.is_empty() {
                        lines.push('\n');
                    }
                    lines.push_str(&notice);
                }
                if !lines.trim().is_empty() {
                    snapshot
                        .transcript
                        .messages
                        .push(rb_ipc::TranscriptMessage::system_text(lines));
                }
                snapshot.daemon.status = "rewound".into();
            }
        }

        // The client opens the fork, which replaces this view.
        ServerEvent::SessionForked { session_id, .. } => {
            snapshot.daemon.status = format!("forked: {session_id}");
        }

        // The client opens the session the plan goes on in, which replaces
        // this view. Here the transcript says why the turn stopped.
        ServerEvent::PlanHandoff { session_id, .. } => {
            snapshot
                .transcript
                .messages
                .push(rb_ipc::TranscriptMessage::system_text(format!(
                    "plan approved: continuing in session {session_id}"
                )));
            snapshot.daemon.status = "plan approved".into();
        }

        ServerEvent::HistoryRefused { op, message, .. } => {
            let verb = match op {
                rb_ipc::HistoryOp::Rewind => "rewind",
                rb_ipc::HistoryOp::Fork => "fork",
                rb_ipc::HistoryOp::Redo => "redo",
            };
            snapshot.transcript.messages.push(command_notice(
                &format!("/{verb}"),
                CommandStatus::Warn,
                format!("Cannot {verb}"),
                vec![message.clone()],
                Vec::new(),
            ));
            snapshot.daemon.status = format!("{verb} refused");
        }

        // An apply this client asked for (ApplyChildChanges). The
        // transcript says what it did; conflicts and refusals name their
        // paths, so the user can see what did not come over.
        ServerEvent::ChildChangesApplied {
            applied,
            already_applied,
            conflicts,
            refused,
            workspace_removed,
            ..
        } => {
            let mut lines = vec![format!(
                "{} path(s) applied, {} already applied, {} conflicted, {} refused{}",
                applied.len(),
                already_applied.len(),
                conflicts.len(),
                refused.len(),
                if workspace_removed {
                    "; the child's workspace copy was removed"
                } else {
                    ""
                },
            )];
            if !already_applied.is_empty() {
                lines.push(format!("  already applied: {}", already_applied.join(", ")));
            }
            for skipped in conflicts.iter().chain(refused.iter()) {
                lines.push(format!("  {}: {}", skipped.path, skipped.reason));
            }
            snapshot
                .transcript
                .messages
                .push(rb_ipc::TranscriptMessage::system_text(lines.join("\n")));
            snapshot.daemon.status = "child changes applied".into();
        }

        ServerEvent::AttachAccepted {
            session_id,
            permission_mode,
            mode_stamp,
            transcript,
            earlier,
            is_input_owner: _,
            provider,
            model,
            reasoning_effort,
            plugins,
            project,
        } => {
            attach_mode(snapshot, &session_id, permission_mode, mode_stamp);
            snapshot.project_config = project;
            snapshot.provider_usage.clear();
            snapshot.provider_usage_generation = 0;
            snapshot.provider_usage_request_id = None;
            snapshot.provider_usage_pending = false;
            snapshot.provider_usage_epoch = 0;
            snapshot.session_id = Some(session_id);
            if let Some(plugins) = plugins {
                snapshot.plugin_set = plugins;
            }
            // The daemon sends the payloads it holds right after this.
            snapshot.plugins.clear();
            snapshot.transcript.child_start_notices.clear();
            snapshot.transcript.messages = transcript;
            snapshot.transcript.earlier = earlier;
            snapshot.runs = RunSnapshot::default();
            snapshot.live = Default::default();
            snapshot.jobs = JobsSnapshot::default();
            snapshot.questions.clear();
            snapshot.daemon.connected = true;
            if let Some(p) = provider {
                snapshot.provider.current = Some(p);
            }
            if let Some(m) = model {
                snapshot.model.current = Some(m);
            }
            if let Some(effort) = reasoning_effort {
                snapshot.model.reasoning_effort = Some(effort.to_string());
            }
        }

        ServerEvent::AttachRejected { reason, .. } => {
            snapshot.daemon.status = format!("attach failed: {reason}");
        }

        // A subscription that resumed the stream changes nothing the stream
        // does not: the events since come after it. Without them it resyncs
        // the transcript like an attach.
        ServerEvent::Subscribed {
            session_id,
            permission_mode,
            mode_stamp,
            is_input_owner: _,
            provider,
            model,
            reasoning_effort,
            replayed,
            transcript,
            earlier,
            last_seq: _,
            plugins,
            project,
        } => {
            attach_mode(snapshot, &session_id, permission_mode, mode_stamp);
            // The session's project and plugins, whether or not the stream
            // resumed: the UI builds its layers from them.
            // An older daemon sends neither: it leaves what the view has.
            if let Some(plugins) = plugins {
                snapshot.project_config = project;
                snapshot.plugin_set = plugins;
            }
            if snapshot.session_id.as_deref() != Some(&session_id) {
                snapshot.provider_usage.clear();
                snapshot.provider_usage_generation = 0;
                snapshot.provider_usage_request_id = None;
                snapshot.provider_usage_pending = false;
                snapshot.provider_usage_epoch = 0;
            }
            snapshot.session_id = Some(session_id);
            if !replayed {
                snapshot.provider_usage.clear();
                snapshot.provider_usage_generation = 0;
                snapshot.provider_usage_request_id = None;
                snapshot.provider_usage_pending = false;
                snapshot.provider_usage_epoch = 0;
                snapshot.transcript.child_start_notices.clear();
                snapshot.transcript.messages = transcript;
                snapshot.transcript.earlier = earlier;
                snapshot.jobs = JobsSnapshot::default();
                snapshot.live = Default::default();
                // The daemon sends the payloads it holds right after this.
                snapshot.plugins.clear();
            }
            // Questions are not part of the stream: the attach is answered
            // with every one still waiting, replayed or not.
            snapshot.questions.clear();
            snapshot.daemon.connected = true;
            if let Some(p) = provider {
                snapshot.provider.current = Some(p);
            }
            if let Some(m) = model {
                snapshot.model.current = Some(m);
            }
            if let Some(effort) = reasoning_effort {
                snapshot.model.reasoning_effort = Some(effort.to_string());
            }
        }

        ServerEvent::DetachAcknowledged { session_id } => {
            // Leaving a session for another is not news: the client already
            // shows the new one.
            if snapshot.session_id.as_deref() == Some(session_id.as_str()) {
                snapshot.daemon.status = format!("detached from {session_id}");
            }
        }

        ServerEvent::AgentList { agents } => {
            let message = if agents.is_empty() {
                command_notice(
                    "/agents types",
                    CommandStatus::Warn,
                    "No agents registered",
                    Vec::new(),
                    Vec::new(),
                )
            } else {
                command_notice(
                    "/agents types",
                    CommandStatus::Info,
                    format!("{} agents", agents.len()),
                    Vec::new(),
                    agents
                        .iter()
                        .map(|agent| {
                            // A fork agent keeps its parent's shape, so its
                            // line says what its context is.
                            let name = if agent.context == "fork" {
                                format!("{} (fork)", agent.name)
                            } else {
                                agent.name.clone()
                            };
                            row(name, agent.description.clone())
                        })
                        .collect(),
                )
            };
            snapshot.transcript.messages.push(message);
            snapshot.daemon.status = format!("{} agents", agents.len());
        }

        ServerEvent::PromptReport { report, .. } => {
            snapshot
                .transcript
                .messages
                .push(rb_ipc::TranscriptMessage::system_text(prompt_report_text(
                    &report,
                )));
            snapshot.daemon.status = format!(
                "system prompt: {} sections, about {} tokens",
                report
                    .sections
                    .iter()
                    .filter(|s| s.omitted.is_none())
                    .count(),
                report.est_tokens
            );
        }

        ServerEvent::PipelineList { pipelines } => {
            snapshot.pipelines.by_id.clear();
            for pipeline in &pipelines {
                snapshot.pipelines.by_id.insert(
                    pipeline.name.clone(),
                    serde_json::json!({
                        "id": pipeline.name,
                        "label": pipeline.label,
                        "description": pipeline.description,
                        "nodes": pipeline.nodes,
                        "status": "available",
                    }),
                );
            }
            snapshot.daemon.status = format!("{} pipelines", pipelines.len());
        }

        ServerEvent::RunList { runs } => {
            if let Some(session_id) = &snapshot.session_id {
                snapshot.live.children = rb_ipc::LiveChild::tree(session_id, &runs);
            }
            snapshot.runs.by_id.clear();
            snapshot.runs.active_count = runs
                .iter()
                .filter(|run| run.status == rb_ipc::AgentRunStatus::Running)
                .count();
            for run in runs {
                snapshot.runs.by_id.insert(
                    run.run_id.clone(),
                    serde_json::json!({
                        "run_id": run.run_id,
                        "agent_id": run.agent,
                        "focus": run.focus,
                        "parent_session_id": run.parent_session_id,
                        "background": run.background,
                        "status": run.status,
                        "label": run.message,
                        "started_at": run.started_at,
                        "elapsed_ms": run.elapsed_ms,
                        "usage": run.usage,
                        "last_context_tokens": run.last_context_tokens,
                        "reasoning_effort": run.reasoning_effort,
                        "context_window": run.context_window,
                        "last_usage": run.last_usage,
                        "session_cost": run.session_cost,
                        "activity": run.activity,
                        "model": run.model,
                        "last_action": run.last_action,
                        "alias": run.alias,
                        "result": run.result,
                        "depth": run.depth,
                        "isolation": run.isolation,
                        "fork": run.fork,
                        "schema": run.schema,
                        "changes": run.changes,
                    }),
                );
            }
            snapshot.daemon.status = format!("{} active runs", snapshot.runs.active_count);
        }

        // The clients of the session on show. An event of another session
        // is not this view's.
        ServerEvent::ClientList {
            session_id,
            clients,
            you,
        } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str()) {
                snapshot.live.clients = clients;
                snapshot.live.you = you.or(snapshot.live.you);
            }
        }
        ServerEvent::ClientAttached { session_id, client } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str()) {
                match snapshot.live.clients.iter_mut().find(|c| c.id == client.id) {
                    Some(known) => *known = client,
                    None => snapshot.live.clients.push(client),
                }
            }
        }
        ServerEvent::ClientDetached {
            session_id,
            client_id,
        } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str()) {
                snapshot.live.clients.retain(|c| c.id != client_id);
            }
        }
        ServerEvent::ClientFocused {
            session_id,
            client_id,
            focus,
        } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str())
                && let Some(client) = snapshot.live.clients.iter_mut().find(|c| c.id == client_id)
            {
                client.focus = focus;
            }
        }

        ServerEvent::InputOwnerChanged {
            session_id,
            client_id,
        } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str()) {
                for client in &mut snapshot.live.clients {
                    client.owns_input = client.id == client_id;
                }
            }
        }

        ServerEvent::TeamList { teams } => {
            snapshot.teams.by_id.clear();
            for team in teams {
                snapshot.teams.by_id.insert(
                    team.id.clone(),
                    serde_json::json!({
                        "id": team.id,
                        "name": team.name,
                        "session_id": team.session_id,
                        "lead": team.lead,
                        "member_count": team.member_count,
                        "members": [],
                        "members_known": false,
                    }),
                );
            }
        }

        ServerEvent::TeamCreated {
            team_id,
            name,
            members,
        } => {
            let member_values: Vec<serde_json::Value> = members
                .iter()
                .map(|member| serde_json::to_value(member).unwrap_or_default())
                .collect();
            let info = serde_json::json!({
                "id": team_id,
                "name": name,
                "member_count": members.len(),
                "members": member_values,
                "members_known": true,
            });
            snapshot
                .teams
                .by_id
                .insert(info["id"].as_str().unwrap_or_default().to_string(), info);
        }

        ServerEvent::TeamMemberAdded { team_id, member } => {
            if let Some(team) = snapshot.teams.by_id.get_mut(&team_id)
                && let Some(team_object) = team.as_object_mut()
            {
                let members_known = team_object
                    .get("members_known")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(true);
                let member_count = if members_known {
                    match team_object
                        .get_mut("members")
                        .and_then(|members| members.as_array_mut())
                    {
                        Some(members) => {
                            members.push(serde_json::to_value(&member).unwrap_or_default());
                            Some(members.len() as u64)
                        }
                        None => None,
                    }
                } else {
                    Some(
                        team_object
                            .get("member_count")
                            .and_then(|value| value.as_u64())
                            .unwrap_or(0)
                            .saturating_add(1),
                    )
                };
                if let Some(member_count) = member_count {
                    team_object.insert(
                        "member_count".to_string(),
                        serde_json::Value::from(member_count),
                    );
                }
            }
        }

        ServerEvent::TeamMemberDropped { team_id, member } => {
            if let Some(team) = snapshot.teams.by_id.get_mut(&team_id)
                && let Some(team_object) = team.as_object_mut()
            {
                let members_known = team_object
                    .get("members_known")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(true);
                let member_count = if members_known {
                    match team_object
                        .get_mut("members")
                        .and_then(|members| members.as_array_mut())
                    {
                        Some(members) => {
                            members.retain(|entry| {
                                entry["name"].as_str().unwrap_or_default() != member
                            });
                            Some(members.len() as u64)
                        }
                        None => None,
                    }
                } else {
                    Some(
                        team_object
                            .get("member_count")
                            .and_then(|value| value.as_u64())
                            .unwrap_or(0)
                            .saturating_sub(1),
                    )
                };
                if let Some(member_count) = member_count {
                    team_object.insert(
                        "member_count".to_string(),
                        serde_json::Value::from(member_count),
                    );
                }
            }
        }

        ServerEvent::TeamMemberAssigned {
            team_id,
            member,
            child_session_id,
        } => {
            let msg = rb_ipc::TranscriptMessage::system_text(format!(
                "team {team_id}: assigned {member} → session {child_session_id}"
            ));
            snapshot.transcript.messages.push(msg);
        }

        ServerEvent::TeamMessageAdded { message } => {
            snapshot
                .teams
                .messages
                .push(serde_json::to_value(&message).unwrap_or_default());
        }

        ServerEvent::ChildSpawned {
            child_session_id,
            agent,
            focus,
            parent_tool_use_id,
            ..
        } => {
            let focus = focus.unwrap_or_else(|| agent.clone());
            let transcript = &mut snapshot.transcript;
            let has_card = parent_tool_use_id.as_deref().is_some_and(|call| {
                transcript
                    .messages
                    .iter()
                    .rev()
                    .flat_map(spawn_call_ids)
                    .any(|id| id == call)
            });
            if !has_card {
                let msg = TranscriptMessage::system_text(format!("→ {focus} started"));
                transcript.child_start_notices.insert(
                    msg.id.clone(),
                    ChildStartNotice {
                        child_session_id: child_session_id.clone(),
                        parent_tool_use_id,
                    },
                );
                transcript.messages.push(msg);
            }
            // A RunList may already have this run (including its background
            // flag), or a finish may have arrived before a replayed start.
            if !snapshot.runs.by_id.contains_key(&child_session_id) {
                snapshot.runs.by_id.insert(
                    child_session_id.clone(),
                    serde_json::json!({
                        "run_id": child_session_id,
                        "agent_id": agent,
                        "focus": focus,
                        "status": "running",
                        "label": focus,
                    }),
                );
                snapshot.runs.active_count += 1;
            }
        }

        ServerEvent::ChildFinished {
            child_session_id,
            agent,
            focus,
            is_error,
            status,
            ..
        } => {
            let outcome = match status {
                Some(rb_schema::transcript::AgentNoticeStatus::Cancelled) => "cancelled",
                Some(rb_schema::transcript::AgentNoticeStatus::Completed) => "succeeded",
                _ if is_error => "failed",
                _ => "succeeded",
            };
            let focus = focus
                .or_else(|| {
                    snapshot
                        .runs
                        .by_id
                        .get(&child_session_id)
                        .and_then(|row| row.get("focus"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| agent.clone());
            let msg = rb_ipc::TranscriptMessage::system_text(format!("← {focus} {outcome}"));
            snapshot.transcript.messages.push(msg);
            if let Some(row) = snapshot.runs.by_id.get_mut(&child_session_id) {
                row["status"] = outcome.into();
            } else {
                snapshot.runs.by_id.insert(
                    child_session_id.clone(),
                    serde_json::json!({
                        "run_id": child_session_id, "agent_id": agent, "focus": focus, "status": outcome,
                    }),
                );
            }
            snapshot.runs.active_count = snapshot
                .runs
                .by_id
                .values()
                .filter(|row| row["status"] == "running")
                .count();
        }

        // The set of the session the view shows. The set every client gets,
        // asked for with no session, is not this session's.
        ServerEvent::PluginList {
            session_id,
            plugins,
        } => {
            if session_id.is_some() && session_id == snapshot.session_id {
                snapshot.plugin_set = plugins;
            }
        }

        // A payload of a plugin's daemon half for its UI half. The view
        // keeps it without reading it, and a null one takes the name away.
        ServerEvent::Plugin {
            session_id,
            plugin,
            name,
            payload,
        } => {
            if session_id
                .as_deref()
                .is_none_or(|id| snapshot.is_session(id))
            {
                if payload.is_null() {
                    if let Some(names) = snapshot.plugins.get_mut(&plugin) {
                        names.remove(&name);
                        if names.is_empty() {
                            snapshot.plugins.remove(&plugin);
                        }
                    }
                } else {
                    snapshot
                        .plugins
                        .entry(plugin)
                        .or_default()
                        .insert(name, payload);
                }
            }
        }

        // The reply to a plugin request belongs to the client that asked,
        // which reads it before the view does.
        ServerEvent::PluginReply { .. } => {}

        ServerEvent::CommandList { .. } => {
            // Registration is handled in `TuiRuntime::handle_server_event`
            // (only an explicit `/skills` request prints; the session-open
            // roster push stays silent).
        }

        // What a command says to the user is a notice, as a client's own:
        // shown and not kept with the conversation the model reads.
        ServerEvent::CommandReply {
            session_id, text, ..
        } => {
            if snapshot.session_id.as_deref() == Some(session_id.as_str())
                && !text.trim().is_empty()
            {
                snapshot
                    .transcript
                    .messages
                    .push(rb_ipc::TranscriptMessage::system_text(text));
            }
        }

        // The end of a command is for the client that ran it: the TUI
        // reads it in `handle_server_event`, and the snapshot has nothing
        // of it.
        ServerEvent::CommandDone { .. } => {}

        // VersionInfo is consumed by the IPC client handshake before the
        // TUI event loop starts, so this arm should never fire in normal
        // operation. Handled here only to satisfy the exhaustive match.
        ServerEvent::DevelopmentStatus { .. } => {}
        ServerEvent::VersionInfo { .. } => {}
        ServerEvent::DaemonSwap { event } => snapshot.daemon.swap = Some(event),
        ServerEvent::Update { event } => snapshot.daemon.update = Some(event),
        ServerEvent::Restarting { to_build } => {
            snapshot.daemon.restarting = Some(to_build.unwrap_or_default());
        }

        // DictationRefined is intercepted in `TuiRuntime::handle_server_event`
        // (inserts the cleaned text at the cursor); nothing to reduce here.
        ServerEvent::DictationRefined { .. } => {}

        // Only a non-interactive client (`rustbucket run`) sets the options
        // these two belong to. The TUI never asks, so neither one arrives.
        ServerEvent::RunOptionsSet { .. }
        | ServerEvent::TurnLimitReached { .. }
        | ServerEvent::SessionStatus { .. } => {}

        // The `ToolError` that follows carries the denial into the transcript.
        ServerEvent::ToolDenied { .. } => {}

        // The note message and the tool result arrive as `MessageAdded`, with
        // the reminders and `modified_by` that these describe.
        ServerEvent::MessageInjected { .. } | ServerEvent::HookPatched { .. } => {}

        // The answer to `ReloadDaemonScripts`, which `rustbucket server reload` sends
        // and reads for itself. No view asks.
        ServerEvent::DaemonScriptsReloaded { .. } => {}

        // The answers a view never asks for: they belong to `rustbucket mcp serve`,
        // which reads its own replies.
        ServerEvent::ServedTools { .. }
        | ServerEvent::ServedToolResult { .. }
        | ServerEvent::ServedToolProgress { .. }
        | ServerEvent::ServedToolsChanged { .. } => {}

        // The answer to a submit says what the daemon did, and the queue
        // that follows says what waits. Neither changes what is drawn.
        ServerEvent::InputAdmitted { .. }
        | ServerEvent::InputRejected { .. }
        | ServerEvent::InputAdmissionUncertain { .. }
        | ServerEvent::InputRemoved { .. } => {}

        ServerEvent::InputQueue { session_id, items } => {
            if snapshot.is_session(&session_id) {
                snapshot.queue = items;
            }
        }

        ServerEvent::Question { question } => {
            if question
                .session_id
                .as_deref()
                .is_none_or(|id| snapshot.is_session(id))
            {
                match snapshot.questions.iter_mut().find(|q| q.id == question.id) {
                    Some(shown) => *shown = question,
                    None => snapshot.questions.push(question),
                }
            }
        }

        ServerEvent::QuestionClosed { id, .. } => {
            snapshot.questions.retain(|question| question.id != id);
        }

        // The message is in the transcript: it no longer waits, whether or
        // not the queue that says so has arrived.
        ServerEvent::InputDelivered {
            session_id,
            client_msg_id,
            ..
        } => {
            if snapshot.is_session(&session_id) {
                snapshot
                    .queue
                    .retain(|item| item.client_msg_id != client_msg_id);
            }
        }

        // The file list of one isolated child, asked by the agents view.
        // The view keeps it in its own state; nothing here is the
        // transcript's business.
        ServerEvent::ChildChangesListed { .. } => {}

        // What a script or a command asked for, or heard of, and the view
        // keeps nothing of: `rb.ui.on("server.event")` and the client's own
        // loop read them.
        ServerEvent::LiveSessions { .. }
        | ServerEvent::SessionResolved { .. }
        | ServerEvent::Detached { .. }
        | ServerEvent::SessionLive { .. }
        | ServerEvent::SessionEnded { .. } => {}
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// `/prompt` as text: a row per section (id, owner, band, bytes), the bands,
/// and what changed against the last session of the same config.
fn prompt_report_text(report: &rb_schema::prompt::PromptReport) -> String {
    use rb_schema::prompt::{PromptChange, SnapshotFrom, owner_word};
    let from = match report.snapshot_from {
        SnapshotFrom::AssembledNow => "assembled now, not sent yet",
        SnapshotFrom::SessionStart => "as the session sends it",
        SnapshotFrom::ResumedSnapshot => "kept from the session's start and replayed",
    };
    let title = match &report.agent {
        Some(agent) => format!("system prompt of agent {agent} ({from})"),
        None => format!("system prompt ({from})"),
    };
    let width = report
        .sections
        .iter()
        .map(|s| s.id.len())
        .max()
        .unwrap_or(0)
        .max(7);
    let owner_width = report
        .sections
        .iter()
        .map(|s| owner_word(&s.owner).len())
        .max()
        .unwrap_or(0)
        .max(5);
    let mut lines = vec![
        title,
        format!(
            "  {:width$}  {:owner_width$}  {:7}  {:>6}",
            "section", "owner", "band", "bytes"
        ),
    ];
    for section in &report.sections {
        let mut line = format!(
            "  {:width$}  {:owner_width$}  {:7}  {:>6}",
            section.id,
            owner_word(&section.owner),
            section.band.as_str(),
            section.bytes
        );
        if let Some(replaced) = &section.replaced {
            line.push_str(&format!("  replaces {}", owner_word(replaced)));
        }
        if !section.offered.is_empty() {
            line.push_str(&format!("  offers {}", section.offered.join(", ")));
        }
        if let Some(why) = &section.omitted {
            line.push_str(&format!("  (left out: {why})"));
        }
        lines.push(line);
    }
    let bands: Vec<String> = report
        .bands
        .iter()
        .map(|b| {
            format!(
                "{} {} bytes{}",
                b.band.as_str(),
                b.bytes,
                if b.cached { "" } else { " (not cached)" }
            )
        })
        .collect();
    lines.push(format!(
        "  {}: {} bytes, about {} tokens",
        bands.join(", "),
        report.total_bytes,
        report.est_tokens
    ));
    for conflict in &report.conflicts {
        lines.push(format!(
            "  conflict on {}: {} (neither applies; name one in prompt.owner)",
            conflict.section,
            conflict.owners.join(" and ")
        ));
    }
    if !report.dropped.is_empty() {
        lines.push(format!(
            "  dropped over the total: {}",
            report.dropped.join(", ")
        ));
    }
    for patch in &report.agent_patches {
        lines.push(format!(
            "  agent {} {} patched by {}",
            patch.agent, patch.field, patch.patched_by
        ));
    }
    if !report.changes.is_empty() {
        lines.push("changed since the last session of this config:".to_string());
        for change in &report.changes {
            lines.push(format!("  {}", change.line()));
            if let PromptChange::CoreChanged { diff, .. } = change {
                lines.extend(diff.lines().map(|line| format!("    {line}")));
            }
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_ipc::*;

    fn make_msg(role: Role, text: &str) -> TranscriptMessage {
        TranscriptMessage {
            id: "test-id".into(),
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
            created_at: 0,
        }
    }

    #[test]
    fn a_prompt_report_shows_a_row_per_section_and_what_changed() {
        use rb_schema::prompt::*;
        use rb_schema::registry::{Layer, Origin};
        let report = PromptReport {
            agent: None,
            shape: Shape::TopLevel,
            sections: vec![
                PromptSectionInfo {
                    id: "core.base.communicating".to_string(),
                    band: Band::Role,
                    owner: Origin {
                        layer: Layer::Plugin,
                        plugin: Some("house".to_string()),
                        source: None,
                    },
                    replaced: Some(Origin::new(Layer::Builtin)),
                    shadowed: Vec::new(),
                    offered: Vec::new(),
                    bytes: 80,
                    sha256: "a".repeat(64),
                    omitted: None,
                },
                PromptSectionInfo {
                    id: "git.rules".to_string(),
                    band: Band::Context,
                    owner: Origin::new(Layer::User),
                    replaced: None,
                    shadowed: Vec::new(),
                    offered: Vec::new(),
                    bytes: 0,
                    sha256: "b".repeat(64),
                    omitted: Some("removed by user".to_string()),
                },
            ],
            bands: vec![BandInfo {
                band: Band::Role,
                bytes: 80,
                cached: true,
                sha256: "c".repeat(64),
            }],
            total_bytes: 80,
            est_tokens: 20,
            conflicts: Vec::new(),
            dropped: Vec::new(),
            agent_patches: Vec::new(),
            snapshot_from: SnapshotFrom::SessionStart,
            changes: vec![PromptChange::CoreChanged {
                section: "core.base.communicating".to_string(),
                owner: "plugin:house".to_string(),
                diff: "-old\n+new\n".to_string(),
            }],
            texts: Vec::new(),
        };
        let mut snap = SessionView::default();
        reduce(
            &mut snap,
            ServerEvent::PromptReport {
                session_id: "s".to_string(),
                report,
            },
        )
        .unwrap();
        let text = match &snap.transcript.messages[0].content[0] {
            ContentBlock::Text { text } => text.clone(),
            other => panic!("{other:?}"),
        };
        assert!(text.starts_with("system prompt (as the session sends it)"));
        assert!(text.contains("core.base.communicating  plugin:house  role"));
        assert!(text.contains("replaces builtin"));
        assert!(text.contains("(left out: removed by user)"));
        assert!(text.contains("role 80 bytes: 80 bytes, about 20 tokens"));
        assert!(
            text.contains("core.base.communicating changed by plugin:house\n    -old\n    +new")
        );
    }

    #[test]
    fn reasoning_effort_reaches_the_model_snapshot() {
        use rb_ipc::ReasoningEffort;
        let mut snap = SessionView::default();
        reduce(
            &mut snap,
            ServerEvent::SessionOpened {
                earlier: 0,
                session_id: "s-1".into(),
                messages: vec![],
                permission_mode: "regular".into(),
                mode_stamp: None,
                usage_total: Usage::default(),
                last_context_tokens: 0,
                session_cost: None,
                working_dir: None,
                provider: None,
                model: Some("gpt-5.4".into()),
                reasoning_effort: Some(ReasoningEffort::Medium),
                context_window: None,
                config_paths: vec![],
                plugins: None,
                project: None,
            },
        )
        .unwrap();
        assert_eq!(snap.model.reasoning_effort.as_deref(), Some("medium"));
        reduce(
            &mut snap,
            ServerEvent::ReasoningEffortChanged {
                effort: ReasoningEffort::Off,
            },
        )
        .unwrap();
        assert_eq!(snap.model.reasoning_effort.as_deref(), Some("off"));
    }

    #[test]
    fn session_opened_fills_snapshot() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::SessionOpened {
                earlier: 0,
                session_id: "s-1".into(),
                messages: vec![make_msg(Role::User, "hi")],
                permission_mode: "regular".into(),
                mode_stamp: None,
                usage_total: Usage::default(),
                last_context_tokens: 42,
                session_cost: None,
                working_dir: Some("/home".into()),
                provider: Some("anthropic".into()),
                model: Some("claude-sonnet-4-5".into()),
                reasoning_effort: None,
                context_window: Some(128_000),
                config_paths: vec![],
                plugins: None,
                project: None,
            },
        )
        .unwrap();

        assert_eq!(snap.session_id, Some("s-1".into()));
        assert_eq!(snap.working_dir, Some("/home".into()));
        assert_eq!(snap.permission.current_mode, Some("regular".into()));
        assert_eq!(snap.transcript.messages.len(), 1);
        assert_eq!(snap.usage.last_context_tokens, 42);
        assert!(snap.daemon.connected);
        assert_eq!(snap.provider.current, Some("anthropic".into()));
        assert_eq!(snap.model.current, Some("claude-sonnet-4-5".into()));
        assert_eq!(snap.model.context_window, Some(128_000));
    }

    fn status(percent: u32, cost: f64) -> rb_schema::status::StatusSnapshot {
        rb_schema::status::StatusSnapshot {
            model: "m".into(),
            context: rb_schema::status::ContextStatus {
                used: 100,
                window: Some(1000),
                percent: Some(percent),
            },
            session_cost: Some(cost),
            running_jobs: 2,
            ..Default::default()
        }
    }

    #[test]
    fn a_status_replaces_the_one_before_it() {
        let mut snap = SessionView::default();
        reduce(
            &mut snap,
            ServerEvent::StatusChanged {
                status: status(10, 0.5),
            },
        )
        .unwrap();
        assert_eq!(snap.status.context.percent, Some(10));
        assert_eq!(snap.status.session_cost, Some(0.5));
        assert_eq!(snap.status.running_jobs, 2);

        let mut next = status(11, 0.6);
        next.running_jobs = 0;
        reduce(&mut snap, ServerEvent::StatusChanged { status: next }).unwrap();
        assert_eq!(snap.status.context.percent, Some(11));
        assert_eq!(snap.status.running_jobs, 0);
    }

    fn in_repo(branch: &str, untracked: u32) -> rb_schema::status::GitStatus {
        use rb_schema::status::{GitChanges, GitHead, GitStatus};
        GitStatus {
            root: "/work/repo".into(),
            head: GitHead::Branch {
                name: branch.into(),
            },
            upstream: None,
            changes: GitChanges {
                untracked,
                paths: untracked,
                ..GitChanges::default()
            },
            operation: None,
            linked_worktree: false,
            stale: false,
        }
    }

    /// The repository the daemon reads reaches the view through the status
    /// event, replaces the last one, and leaves with the repository.
    #[test]
    fn the_git_state_follows_the_status_events() {
        let mut snap = SessionView::default();
        let mut with = status(10, 0.5);
        with.git = Some(in_repo("main", 0));
        reduce(&mut snap, ServerEvent::StatusChanged { status: with }).unwrap();
        assert_eq!(
            snap.status.git.as_ref().and_then(|git| git.head.branch()),
            Some("main")
        );

        let mut dirty = status(10, 0.5);
        dirty.git = Some(in_repo("main", 2));
        reduce(&mut snap, ServerEvent::StatusChanged { status: dirty }).unwrap();
        assert_eq!(
            snap.status.git.as_ref().map(|g| g.changes.untracked),
            Some(2)
        );

        reduce(
            &mut snap,
            ServerEvent::StatusChanged {
                status: status(10, 0.5),
            },
        )
        .unwrap();
        assert_eq!(
            snap.status.git, None,
            "a directory that left the repository"
        );
    }

    /// A view saved by a build from before the field loads with no repository,
    /// and one with none saves without the key.
    #[test]
    fn a_saved_view_from_before_the_git_field_loads() {
        let mut snap = SessionView {
            status: status(42, 0.1),
            ..SessionView::default()
        };
        let mut saved = serde_json::to_value(&snap).unwrap();
        assert!(saved["status"].get("git").is_none(), "{saved}");
        saved["status"].as_object_mut().unwrap().remove("git");
        snap = serde_json::from_value(saved).unwrap();
        assert_eq!(snap.status.git, None);
        assert_eq!(snap.status.context.percent, Some(42));
    }

    #[test]
    fn opening_another_session_drops_the_status_of_the_last() {
        let mut snap = SessionView {
            status: status(90, 9.0),
            ..SessionView::default()
        };
        reduce(
            &mut snap,
            ServerEvent::SessionOpened {
                earlier: 0,
                session_id: "s-2".into(),
                messages: vec![],
                permission_mode: "regular".into(),
                mode_stamp: None,
                usage_total: Usage::default(),
                last_context_tokens: 0,
                session_cost: None,
                working_dir: None,
                provider: None,
                model: None,
                reasoning_effort: None,
                context_window: None,
                config_paths: vec![],
                plugins: None,
                project: None,
            },
        )
        .unwrap();
        assert_eq!(snap.status, Default::default());
    }

    fn waiting(id: &str, seq: u64) -> rb_ipc::QueuedInput {
        rb_ipc::QueuedInput {
            client_msg_id: id.into(),
            seq,
            delivery: rb_ipc::Delivery::Queue,
            text: format!("message {id}"),
            images: Vec::new(),
            from: "tui".into(),
        }
    }

    #[test]
    fn the_queue_is_what_the_daemon_last_listed_and_a_delivered_message_leaves_it() {
        let mut snap = SessionView {
            session_id: Some("s-1".into()),
            ..SessionView::default()
        };
        let list = |items| ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items,
        };
        reduce(&mut snap, list(vec![waiting("a", 1), waiting("b", 2)])).unwrap();
        assert_eq!(snap.queue.len(), 2);

        // The delivery is news before the next list is.
        reduce(
            &mut snap,
            ServerEvent::InputDelivered {
                session_id: "s-1".into(),
                client_msg_id: "a".into(),
                seq: 1,
                delivery: rb_ipc::Delivery::Queue,
                starts_turn: true,
            },
        )
        .unwrap();
        let ids: Vec<_> = snap
            .queue
            .iter()
            .map(|i| i.client_msg_id.as_str())
            .collect();
        assert_eq!(ids, ["b"]);

        // A list of another session is not this view's.
        reduce(
            &mut snap,
            ServerEvent::InputQueue {
                session_id: "s-2".into(),
                items: vec![],
            },
        )
        .unwrap();
        assert_eq!(snap.queue.len(), 1);

        reduce(&mut snap, list(vec![])).unwrap();
        assert!(snap.queue.is_empty());
    }

    #[test]
    fn opening_another_session_drops_the_queue_of_the_last() {
        let mut snap = SessionView {
            session_id: Some("s-1".into()),
            queue: vec![waiting("a", 1)],
            ..SessionView::default()
        };
        reduce(
            &mut snap,
            ServerEvent::SessionOpened {
                earlier: 0,
                session_id: "s-2".into(),
                messages: vec![],
                permission_mode: "regular".into(),
                mode_stamp: None,
                usage_total: Usage::default(),
                last_context_tokens: 0,
                session_cost: None,
                working_dir: None,
                provider: None,
                model: None,
                reasoning_effort: None,
                context_window: None,
                config_paths: vec![],
                plugins: None,
                project: None,
            },
        )
        .unwrap();
        assert!(snap.queue.is_empty());
    }

    #[test]
    fn session_opened_without_provider_model_is_backward_compatible() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::SessionOpened {
                earlier: 0,
                session_id: "s-1".into(),
                messages: vec![make_msg(Role::User, "hi")],
                permission_mode: "regular".into(),
                mode_stamp: None,
                usage_total: Usage::default(),
                last_context_tokens: 0,
                session_cost: None,
                working_dir: None,
                provider: None,
                model: None,
                reasoning_effort: None,
                context_window: None,
                config_paths: vec![],
                plugins: None,
                project: None,
            },
        )
        .unwrap();

        assert_eq!(snap.session_id, Some("s-1".into()));
        assert!(snap.provider.current.is_none());
        assert!(snap.model.current.is_none());
    }

    #[test]
    fn streaming_deltas_update_and_finish_appends() {
        let mut snap = SessionView::default();

        reduce(&mut snap, ServerEvent::AssistantMessageStart).unwrap();
        assert!(snap.transcript.streaming.waiting);

        reduce(
            &mut snap,
            ServerEvent::AssistantTextDelta {
                text: "hello".into(),
            },
        )
        .unwrap();
        assert_eq!(snap.transcript.streaming.text, "hello");
        assert!(!snap.transcript.streaming.waiting);

        reduce(
            &mut snap,
            ServerEvent::AssistantMessageFinished {
                message: make_msg(Role::Assistant, "hello"),
            },
        )
        .unwrap();
        assert!(snap.transcript.streaming.text.is_empty());
        assert_eq!(snap.transcript.messages.len(), 1);
    }

    fn retry(attempt: u32) -> ServerEvent {
        ServerEvent::ProviderRetry {
            attempt,
            max_retries: 5,
            cause: rb_ipc::RetryCause::RateLimited,
            status: Some(429),
            reason: "Anthropic rate limit reached (HTTP 429)".into(),
            delay_ms: 2_000,
            retry_at: 1_000_000 + u64::from(attempt) * 2_000,
        }
    }

    /// The wait shows while it lasts, a later retry replaces it, and
    /// whatever comes next of the request or the turn clears it.
    #[test]
    fn a_retry_shows_until_the_request_or_the_turn_moves_on() {
        let mut snap = SessionView::default();
        reduce(&mut snap, retry(1)).unwrap();
        reduce(&mut snap, retry(2)).unwrap();
        assert_eq!(
            snap.transcript.streaming.retry,
            Some(RetryView {
                attempt: 2,
                max_retries: 5,
                cause: rb_ipc::RetryCause::RateLimited,
                status: Some(429),
                reason: "Anthropic rate limit reached (HTTP 429)".into(),
                delay_ms: 2_000,
                retry_at: 1_004_000,
            })
        );

        let session_id = || "s".to_string();
        let clears = [
            ServerEvent::AssistantMessageStart,
            ServerEvent::AssistantTextDelta { text: "hi".into() },
            ServerEvent::AssistantThinkingDelta { text: "hm".into() },
            ServerEvent::AssistantToolUseStart {
                id: "t1".into(),
                name: "read_file".into(),
            },
            ServerEvent::TurnReady {
                session_id: session_id(),
            },
            ServerEvent::TurnCancelled {
                session_id: session_id(),
            },
            ServerEvent::Error {
                message: "gave up after 5 retries".into(),
                code: None,
            },
        ];
        for event in clears {
            let name = format!("{event:?}");
            let mut snap = SessionView::default();
            reduce(&mut snap, retry(1)).unwrap();
            reduce(&mut snap, event).unwrap();
            assert_eq!(snap.transcript.streaming.retry, None, "{name}");
        }
    }

    /// Three rate limits and then the reply, as the stream brings them: the
    /// transcript holds the reply and no line for any of the waits.
    #[test]
    fn retries_that_end_in_a_reply_leave_only_the_reply() {
        let mut snap = SessionView::default();
        for event in [
            retry(1),
            retry(2),
            retry(3),
            ServerEvent::AssistantMessageStart,
            ServerEvent::AssistantTextDelta {
                text: "made it".into(),
            },
            ServerEvent::AssistantMessageFinished {
                message: make_msg(Role::Assistant, "made it"),
            },
            ServerEvent::TurnReady {
                session_id: "s".into(),
            },
        ] {
            reduce(&mut snap, event).unwrap();
        }
        let roles: Vec<Role> = snap.transcript.messages.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::Assistant]);
        assert_eq!(snap.transcript.streaming.retry, None);
    }

    fn make_tool_use_msg(id: &str, name: &str) -> TranscriptMessage {
        TranscriptMessage {
            id: "asst-1".into(),
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: name.into(),
                input: serde_json::json!({}),
                preview: None,
            }],
            created_at: 0,
        }
    }

    #[test]
    fn assistant_message_with_tools_marks_tools_executing() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::AssistantMessageFinished {
                message: make_tool_use_msg("t1", "read_file"),
            },
        )
        .unwrap();

        assert!(
            snap.transcript.streaming.tools_executing,
            "an assistant message with tool_uses must mark tools_executing so the \
             indicator persists through tool execution and post-tool inference"
        );
        // No streamed content yet, but the turn is still in flight.
        assert!(!snap.transcript.streaming.waiting);
        assert!(snap.transcript.streaming.text.is_empty());
    }

    #[test]
    fn assistant_message_without_tools_clears_tools_executing() {
        let mut snap = SessionView::default();
        snap.transcript.streaming.tools_executing = true;

        // The post-tool inference completes with a plain text answer (no tools):
        // the turn is now truly done and the indicator must clear to idle.
        reduce(
            &mut snap,
            ServerEvent::AssistantMessageFinished {
                message: make_msg(Role::Assistant, "all done"),
            },
        )
        .unwrap();

        assert!(!snap.transcript.streaming.tools_executing);
        assert_eq!(snap.daemon.status, "ready");
    }

    #[test]
    fn next_assistant_start_clears_tools_executing() {
        let mut snap = SessionView::default();
        snap.transcript.streaming.tools_executing = true;

        // Post-tool inference begins streaming: the daemon emits a fresh
        // AssistantMessageStart, which resets streaming and hands the indicator
        // back to the normal waiting/streaming path.
        reduce(&mut snap, ServerEvent::AssistantMessageStart).unwrap();

        assert!(!snap.transcript.streaming.tools_executing);
        assert!(snap.transcript.streaming.waiting);
    }

    #[test]
    fn error_clears_tools_executing() {
        let mut snap = SessionView::default();
        snap.transcript.streaming.tools_executing = true;

        // A failure during the post-tool window must not strand the indicator:
        // tools_executing has to clear so the spinner / is_agent_running reset.
        reduce(
            &mut snap,
            ServerEvent::Error {
                message: "boom".into(),
                code: None,
            },
        )
        .unwrap();

        assert!(!snap.transcript.streaming.tools_executing);
        assert_eq!(snap.daemon.status, "error (see transcript)");
    }

    #[test]
    fn a_plugins_notice_is_the_status_line_and_names_who_asked() {
        let notice = |source: &str, title: Option<&str>, level| ServerEvent::PluginNotice {
            session_id: Some("s-1".into()),
            source: source.into(),
            title: title.map(str::to_string),
            text: "the build finished".into(),
            level,
            desktop: false,
        };
        let mut snap = SessionView {
            session_id: Some("s-1".into()),
            ..Default::default()
        };
        reduce(&mut snap, notice("user", None, rb_ipc::NoticeLevel::Info)).unwrap();
        assert_eq!(snap.daemon.status, "the build finished");
        reduce(
            &mut snap,
            notice("plugin:ci", Some("ci"), rb_ipc::NoticeLevel::Warn),
        )
        .unwrap();
        assert_eq!(
            snap.daemon.status,
            "plugin:ci: warning: ci: the build finished"
        );
        reduce(
            &mut snap,
            notice("project", None, rb_ipc::NoticeLevel::Error),
        )
        .unwrap();
        assert_eq!(snap.daemon.status, "project: error: the build finished");
    }

    #[test]
    fn batch_approval_request_fills_batch() {
        let mut snap = SessionView {
            session_id: Some("s-1".into()),
            ..Default::default()
        };

        reduce(
            &mut snap,
            ServerEvent::BatchApprovalRequested {
                session_id: "s-1".into(),
                items: vec![BatchApprovalItem {
                    tool_use_id: None,
                    grants: None,
                    cwd: None,
                    approval_id: "ap-1".into(),
                    tool_name: "shell".into(),
                    args: serde_json::json!({"cmd": "ls"}),
                    reason: "needs approval".into(),
                    mode: "regular".into(),
                    matched_rules: vec!["rule.ask-shell".into()],
                    has_preview: false,
                    preview: None,
                    choices: Vec::new(),
                    editable: None,
                    served: false,
                    auto_review: None,
                }],
                held_allow: vec![],
            },
        )
        .unwrap();

        assert_eq!(snap.approval.batch.len(), 1);
        let approval = &snap.approval.batch[0];
        assert_eq!(approval.approval_id, "ap-1");
        assert_eq!(approval.tool_name, "shell");
        assert_eq!(approval.reason.as_deref(), Some("needs approval"));
    }

    #[test]
    fn the_reviewed_calls_leave_the_view_as_the_batch_settles_them() {
        let mut snap = SessionView::default();
        let review = |id: &str| ServerEvent::ToolReviewStarted {
            tool_use_id: id.into(),
        };
        reduce(&mut snap, review("a")).unwrap();
        reduce(&mut snap, review("a")).unwrap();
        reduce(&mut snap, review("b")).unwrap();
        assert_eq!(snap.transcript.reviewing, vec!["a", "b"]);

        // The call's result settles it alone; the other stays under review.
        reduce(
            &mut snap,
            ServerEvent::MessageAdded {
                message: TranscriptMessage {
                    id: "m-1".into(),
                    role: Role::Tool,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "a".into(),
                        output: String::new(),
                        is_error: false,
                        tool_name: None,
                        input: None,
                        display: None,
                        modified_by: Vec::new(),
                        cleared_at: None,
                        images: Vec::new(),
                    }],
                    created_at: 0,
                },
            },
        )
        .unwrap();
        assert_eq!(snap.transcript.reviewing, vec!["b"]);

        // A card for the batch takes the calls out of review: the turn waits
        // on the user now.
        reduce(
            &mut snap,
            ServerEvent::BatchApprovalRequested {
                session_id: "s-1".into(),
                items: vec![],
                held_allow: vec![],
            },
        )
        .unwrap();
        assert!(snap.transcript.reviewing.is_empty());

        // The reviewer's circuit opens on provider failures and closes again
        // on a verdict; the turn's end starts it closed whatever it was.
        reduce(&mut snap, ServerEvent::AutoReviewCircuit { open: true }).unwrap();
        assert!(snap.permission.auto_review_blocked);
        reduce(&mut snap, ServerEvent::AutoReviewCircuit { open: false }).unwrap();
        assert!(!snap.permission.auto_review_blocked);
        reduce(&mut snap, ServerEvent::AutoReviewCircuit { open: true }).unwrap();
        reduce(
            &mut snap,
            ServerEvent::TurnReady {
                session_id: "s-1".into(),
            },
        )
        .unwrap();
        assert!(!snap.permission.auto_review_blocked);
        assert!(snap.transcript.reviewing.is_empty());
    }

    #[test]
    fn workspace_roots_refresh_the_snapshot_and_print_a_notice() {
        use rb_ipc::{WorkspaceRootInfo, WorkspaceRootOrigin};
        let mut snap = SessionView::default();
        let roots = vec![
            WorkspaceRootInfo {
                path: "/work".into(),
                writable: true,
                origin: WorkspaceRootOrigin::Cwd,
            },
            WorkspaceRootInfo {
                path: "/srv/docs".into(),
                writable: false,
                origin: WorkspaceRootOrigin::Added,
            },
        ];

        reduce(
            &mut snap,
            ServerEvent::WorkspaceRoots {
                session_id: "s-1".into(),
                roots: roots.clone(),
                notice: None,
            },
        )
        .unwrap();
        assert_eq!(snap.workspace_roots.len(), 2);
        assert_eq!(snap.workspace_roots[1].path, "/srv/docs");
        assert!(!snap.workspace_roots[1].writable);
        assert_eq!(snap.workspace_roots[1].origin, "added");
        assert!(snap.transcript.messages.is_empty(), "no notice, no line");

        reduce(
            &mut snap,
            ServerEvent::WorkspaceRoots {
                session_id: "s-1".into(),
                roots,
                notice: Some("added /srv/docs to the workspace".into()),
            },
        )
        .unwrap();
        assert_eq!(snap.transcript.messages.len(), 1);
    }

    #[test]
    fn batch_approval_multiple_items() {
        let mut snap = SessionView {
            session_id: Some("s-1".into()),
            ..Default::default()
        };

        reduce(
            &mut snap,
            ServerEvent::BatchApprovalRequested {
                session_id: "s-1".into(),
                items: vec![
                    BatchApprovalItem {
                        tool_use_id: None,
                        grants: None,
                        cwd: None,
                        approval_id: "ap-1".into(),
                        tool_name: "shell".into(),
                        args: serde_json::json!({"cmd": "ls"}),
                        reason: "needs approval".into(),
                        mode: "regular".into(),
                        matched_rules: vec!["rule.ask-shell".into()],
                        has_preview: false,
                        preview: None,
                        choices: Vec::new(),
                        editable: None,
                        served: false,
                        auto_review: None,
                    },
                    BatchApprovalItem {
                        tool_use_id: None,
                        grants: None,
                        cwd: None,
                        approval_id: "ap-2".into(),
                        tool_name: "file_write".into(),
                        args: serde_json::json!({"path": "/tmp/x"}),
                        reason: "needs approval".into(),
                        mode: "regular".into(),
                        matched_rules: vec!["rule.ask-file-write".into()],
                        has_preview: false,
                        preview: None,
                        choices: Vec::new(),
                        editable: None,
                        served: false,
                        auto_review: None,
                    },
                ],
                held_allow: vec![],
            },
        )
        .unwrap();

        assert_eq!(snap.approval.batch.len(), 2);
        assert_eq!(snap.approval.batch[0].approval_id, "ap-1");
        assert_eq!(snap.approval.batch[1].approval_id, "ap-2");
    }

    #[test]
    fn provider_model_events_update_snapshots() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::ProviderChanged {
                provider: "anthropic".into(),
                model: "claude-3".into(),
                context_window: Some(200_000),
            },
        )
        .unwrap();
        assert_eq!(snap.provider.current, Some("anthropic".into()));
        assert_eq!(snap.model.current, Some("claude-3".into()));
        assert_eq!(snap.model.context_window, Some(200_000));

        reduce(
            &mut snap,
            ServerEvent::ModelChanged {
                model: "claude-4".into(),
                context_window: Some(1_000_000),
            },
        )
        .unwrap();
        assert_eq!(snap.model.current, Some("claude-4".into()));
        assert_eq!(snap.model.context_window, Some(1_000_000));
    }

    #[test]
    fn model_list_keeps_the_catalog_details_of_each_model() {
        let mut snap = SessionView::default();
        let detail = rb_ipc::ModelDetail {
            context_window: Some(200_000),
            input_per_mtok: Some(3.0),
            output_per_mtok: Some(15.0),
            reasoning: true,
            vision: false,
        };
        reduce(
            &mut snap,
            ServerEvent::ModelList {
                provider: "all".into(),
                models: vec!["anthropic/claude-sonnet".into(), "zai/glm-5".into()],
                current: "glm-5".into(),
                source: rb_ipc::ModelListSource::Configured,
                context_window: None,
                details: [("anthropic/claude-sonnet".to_string(), detail.clone())].into(),
            },
        )
        .unwrap();
        assert_eq!(snap.model.details.len(), 1);
        assert_eq!(snap.model.details["anthropic/claude-sonnet"], detail);

        // A later list replaces the details with its own: a model that left
        // the list leaves no stale figure behind.
        reduce(
            &mut snap,
            ServerEvent::ModelList {
                provider: "all".into(),
                models: vec!["zai/glm-5".into()],
                current: "glm-5".into(),
                source: rb_ipc::ModelListSource::Configured,
                context_window: None,
                details: Default::default(),
            },
        )
        .unwrap();
        assert!(snap.model.details.is_empty());
    }

    #[test]
    fn model_changed_sets_context_window() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::ModelChanged {
                model: "glm-5".into(),
                context_window: Some(131_072),
            },
        )
        .unwrap();

        assert_eq!(snap.model.context_window, Some(131_072));
    }

    #[test]
    fn model_changed_none_clears_stale_context_window() {
        // Switching to a model the catalog doesn't know (or an older daemon)
        // carries `context_window: None`, which MUST overwrite a previously
        // cached window rather than leave the stale value in place.
        let mut snap = SessionView::default();
        snap.model.context_window = Some(200_000);

        reduce(
            &mut snap,
            ServerEvent::ModelChanged {
                model: "unknown-model".into(),
                context_window: None,
            },
        )
        .unwrap();

        assert_eq!(snap.model.context_window, None);
    }

    #[test]
    fn provider_changed_none_clears_stale_context_window() {
        let mut snap = SessionView::default();
        snap.model.context_window = Some(200_000);

        reduce(
            &mut snap,
            ServerEvent::ProviderChanged {
                provider: "custom".into(),
                model: "unknown-model".into(),
                context_window: None,
            },
        )
        .unwrap();

        assert_eq!(snap.model.context_window, None);
    }

    /// Extract the plain text of a transcript message (test helper).
    fn transcript_text(msg: &TranscriptMessage) -> String {
        msg.content
            .iter()
            .filter_map(|b| match b {
                rb_ipc::ContentBlock::Text { text } => Some(text.clone()),
                // A command's answer reads as its title and lines.
                rb_ipc::ContentBlock::CommandNotice { title, lines, .. } => Some(
                    title
                        .iter()
                        .chain(lines.iter())
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn only_nonblank_replies_for_this_session_are_searchable_notices() {
        let mut snap = SessionView {
            session_id: Some("here".into()),
            ..Default::default()
        };
        let detail = "  config reloaded\n  by a script";
        for (session, text) in [("other", "foreign"), ("here", " \n "), ("here", detail)] {
            reduce(
                &mut snap,
                ServerEvent::CommandReply {
                    session_id: session.into(),
                    command: "inspect".into(),
                    text: text.into(),
                },
            )
            .unwrap();
        }
        assert_eq!(snap.transcript.messages.len(), 1);
        assert_eq!(
            search::collect_search_text(&snap.transcript.messages[0]),
            detail
        );
    }

    #[test]
    fn provider_changed_pushes_single_qualified_notice() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::ProviderChanged {
                provider: "openai-chatgpt".into(),
                model: "gpt-5.6-sol".into(),
                context_window: None,
            },
        )
        .unwrap();

        assert_eq!(snap.transcript.messages.len(), 1);
        assert_eq!(
            transcript_text(&snap.transcript.messages[0]),
            "Model switched\nopenai-chatgpt/gpt-5.6-sol"
        );
    }

    #[test]
    fn model_changed_prefixes_active_provider() {
        let mut snap = SessionView::default();
        snap.provider.current = Some("zai".into());

        reduce(
            &mut snap,
            ServerEvent::ModelChanged {
                model: "glm-5".into(),
                context_window: None,
            },
        )
        .unwrap();

        assert_eq!(snap.transcript.messages.len(), 1);
        assert_eq!(
            transcript_text(&snap.transcript.messages[0]),
            "Model switched\nzai/glm-5"
        );
    }

    #[test]
    fn model_changed_without_provider_omits_prefix() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::ModelChanged {
                model: "glm-5".into(),
                context_window: None,
            },
        )
        .unwrap();

        assert_eq!(snap.transcript.messages.len(), 1);
        assert_eq!(
            transcript_text(&snap.transcript.messages[0]),
            "Model switched\nglm-5"
        );
    }

    #[test]
    fn team_message_event_updates_messages() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::TeamMessageAdded {
                message: TeamMessageView {
                    id: "msg-1".into(),
                    team_id: "t-1".into(),
                    from: "agent-a".into(),
                    to: TeamMessageRecipient::Lead,
                    kind: TeamMessageKindSpec::Status,
                    body: "hello".into(),
                    created_at: 1234,
                },
            },
        )
        .unwrap();

        assert_eq!(snap.teams.messages.len(), 1);
    }

    #[test]
    fn child_start_notice_identity_is_client_only_and_cleared_on_replacement() {
        let mut snap = SessionView::default();
        for (child, call) in [("a", Some("spawn-a")), ("b", None)] {
            reduce(
                &mut snap,
                ServerEvent::ChildSpawned {
                    parent_session_id: "p".into(),
                    child_session_id: child.into(),
                    agent: "explore".into(),
                    focus: Some("same title".into()),
                    parent_tool_use_id: call.map(str::to_owned),
                    surface: Default::default(),
                },
            )
            .unwrap();
        }
        for (message, (child, call)) in snap
            .transcript
            .messages
            .iter()
            .zip([("a", Some("spawn-a")), ("b", None)])
        {
            let notice = &snap.transcript.child_start_notices[&message.id];
            assert_eq!(notice.child_session_id, child);
            assert_eq!(notice.parent_tool_use_id.as_deref(), call);
        }
        let old: super::super::TranscriptSnapshot =
            serde_json::from_value(serde_json::json!({"messages": [], "streaming": {
                "text": "", "thinking": "", "tool_uses": [], "waiting": false,
                "tools_executing": false
            }}))
            .unwrap();
        assert!(old.child_start_notices.is_empty());
        let transcript = snap.transcript.messages.clone();
        reduce(
            &mut snap,
            ServerEvent::AttachAccepted {
                earlier: 0,
                session_id: "p".into(),
                permission_mode: Some("regular".into()),
                mode_stamp: None,
                transcript,
                is_input_owner: true,
                provider: None,
                model: None,
                reasoning_effort: None,
                plugins: None,
                project: None,
            },
        )
        .unwrap();
        assert_eq!(snap.transcript.messages.len(), 2);
        assert!(snap.transcript.child_start_notices.is_empty());
    }

    #[test]
    fn run_list_and_replayed_start_do_not_double_count() {
        let mut snap = SessionView::default();
        reduce(
            &mut snap,
            ServerEvent::RunList {
                runs: vec![rb_ipc::RunInfo {
                    run_id: "c".into(),
                    parent_session_id: "p".into(),
                    agent: "explore".into(),
                    focus: Some("Inspect parser".into()),
                    status: rb_ipc::AgentRunStatus::Running,
                    message: None,
                    background: true,
                    started_at: Some(123),
                    elapsed_ms: Some(456),
                    usage: Some(rb_schema::usage::Usage {
                        input_tokens: 17,
                        output_tokens: 3,
                        ..Default::default()
                    }),
                    last_context_tokens: 20,
                    reasoning_effort: Some(rb_schema::model::ReasoningEffort::High),
                    context_window: Some(100),
                    last_usage: None,
                    session_cost: None,
                    activity: Some("thinking".into()),
                    model: Some("anthropic/claude-sonnet-5-5".into()),
                    last_action: Some("Read engine.rs".into()),
                    alias: "inspect-parser".into(),
                    result: None,
                    depth: 0,
                    isolation: None,
                    fork: false,
                    schema: false,
                    changes: None,
                }],
            },
        )
        .unwrap();
        reduce(
            &mut snap,
            ServerEvent::ChildSpawned {
                parent_session_id: "p".into(),
                child_session_id: "c".into(),
                agent: "explore".into(),
                focus: Some("Inspect parser".into()),
                parent_tool_use_id: None,
                surface: Default::default(),
            },
        )
        .unwrap();
        assert_eq!(snap.runs.active_count, 1);
        assert_eq!(snap.runs.by_id["c"]["background"], true);
        assert_eq!(snap.runs.by_id["c"]["parent_session_id"], "p");
        assert_eq!(snap.runs.by_id["c"]["started_at"], 123);
        assert_eq!(snap.runs.by_id["c"]["elapsed_ms"], 456);
        assert_eq!(snap.runs.by_id["c"]["usage"]["input_tokens"], 17);
        assert_eq!(snap.runs.by_id["c"]["reasoning_effort"], "high");
        assert_eq!(snap.runs.by_id["c"]["context_window"], 100);
        assert_eq!(snap.runs.by_id["c"]["activity"], "thinking");
        assert_eq!(snap.runs.by_id["c"]["model"], "anthropic/claude-sonnet-5-5");
        assert_eq!(snap.runs.by_id["c"]["last_action"], "Read engine.rs");
        assert_eq!(snap.runs.by_id["c"]["alias"], "inspect-parser");
        reduce(
            &mut snap,
            ServerEvent::ChildFinished {
                parent_session_id: "p".into(),
                child_session_id: "c".into(),
                agent: "explore".into(),
                focus: None,
                is_error: true,
                status: Some(rb_schema::transcript::AgentNoticeStatus::Failed),
            },
        )
        .unwrap();
        assert_eq!(snap.runs.active_count, 0);
        assert_eq!(snap.runs.by_id["c"]["status"], "failed");
        reduce(
            &mut snap,
            ServerEvent::ChildSpawned {
                parent_session_id: "p".into(),
                child_session_id: "c".into(),
                agent: "explore".into(),
                focus: Some("Inspect parser".into()),
                parent_tool_use_id: None,
                surface: Default::default(),
            },
        )
        .unwrap();
        assert_eq!(snap.runs.active_count, 0);
        assert_eq!(snap.runs.by_id["c"]["status"], "failed");
        assert_eq!(snap.runs.by_id["c"]["background"], true);
        assert_eq!(snap.runs.by_id["c"]["focus"], "Inspect parser");
        let transcript = serde_json::to_string(&snap.transcript.messages).unwrap();
        assert!(transcript.contains("Inspect parser failed"), "{transcript}");
        assert!(!transcript.contains("(c)"), "{transcript}");
    }

    #[test]
    fn cancelled_child_is_not_failed_in_the_roster_or_transcript() {
        let mut snap = SessionView::default();
        reduce(
            &mut snap,
            ServerEvent::ChildSpawned {
                parent_session_id: "p".into(),
                child_session_id: "c".into(),
                agent: "explore".into(),
                focus: Some("Inspect parser".into()),
                parent_tool_use_id: None,
                surface: Default::default(),
            },
        )
        .unwrap();
        reduce(
            &mut snap,
            ServerEvent::ChildFinished {
                parent_session_id: "p".into(),
                child_session_id: "c".into(),
                agent: "explore".into(),
                focus: None,
                is_error: true,
                status: Some(rb_schema::transcript::AgentNoticeStatus::Cancelled),
            },
        )
        .unwrap();
        assert_eq!(snap.runs.by_id["c"]["status"], "cancelled");
        assert_eq!(snap.runs.active_count, 0);
        let text = serde_json::to_string(&snap.transcript.messages).unwrap();
        assert!(text.contains("Inspect parser cancelled"), "{text}");
    }

    #[test]
    fn child_spawn_increments_active_count() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::ChildSpawned {
                parent_session_id: "s-1".into(),
                child_session_id: "s-2-superlong".into(),
                agent: "worker".into(),
                focus: None,
                parent_tool_use_id: None,
                surface: rb_schema::session::SpawnSurface::Inline,
            },
        )
        .unwrap();

        assert_eq!(snap.runs.active_count, 1);
        assert!(snap.runs.by_id.contains_key("s-2-superlong"));

        reduce(
            &mut snap,
            ServerEvent::ChildFinished {
                parent_session_id: "s-1".into(),
                child_session_id: "s-2-superlong".into(),
                agent: "worker".into(),
                focus: None,
                is_error: false,
                status: None,
            },
        )
        .unwrap();

        assert_eq!(snap.runs.active_count, 0);
        assert_eq!(snap.runs.by_id["s-2-superlong"]["status"], "succeeded");
    }

    #[test]
    fn team_list_replaces_stale_entries() {
        let mut snap = SessionView::default();
        snap.teams.by_id.insert(
            "stale".into(),
            serde_json::json!({ "id": "stale", "name": "old" }),
        );

        reduce(
            &mut snap,
            ServerEvent::TeamList {
                teams: vec![RuntimeTeamInfo {
                    id: "team-1".into(),
                    name: "Alpha".into(),
                    session_id: "s-1".into(),
                    lead: Some("lead".into()),
                    member_count: 1,
                }],
            },
        )
        .unwrap();

        assert!(!snap.teams.by_id.contains_key("stale"));
        assert!(snap.teams.by_id.contains_key("team-1"));
    }

    #[test]
    fn team_created_initializes_members_for_followup_updates() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::TeamCreated {
                team_id: "team-1".into(),
                name: "Alpha".into(),
                members: vec![RuntimeTeamMemberInfo {
                    name: "lead".into(),
                    agent: "planner".into(),
                    status: "idle".into(),
                }],
            },
        )
        .unwrap();

        let created_members = snap.teams.by_id["team-1"]["members"]
            .as_array()
            .expect("team should store member array after TeamCreated");
        assert_eq!(created_members.len(), 1);

        reduce(
            &mut snap,
            ServerEvent::TeamMemberAdded {
                team_id: "team-1".into(),
                member: RuntimeTeamMemberInfo {
                    name: "worker".into(),
                    agent: "executor".into(),
                    status: "running".into(),
                },
            },
        )
        .unwrap();

        let members_after_add = snap.teams.by_id["team-1"]["members"]
            .as_array()
            .expect("members must stay materialized");
        assert_eq!(members_after_add.len(), 2);

        reduce(
            &mut snap,
            ServerEvent::TeamMemberDropped {
                team_id: "team-1".into(),
                member: "lead".into(),
            },
        )
        .unwrap();

        let members_after_drop = snap.teams.by_id["team-1"]["members"]
            .as_array()
            .expect("members must stay materialized");
        assert_eq!(members_after_drop.len(), 1);
        assert_eq!(
            members_after_drop[0]["name"].as_str(),
            Some("worker"),
            "drop should remove the requested member"
        );
    }
    #[test]
    fn team_member_count_updates_from_snapshot_count_when_members_unknown() {
        let mut snap = SessionView::default();

        reduce(
            &mut snap,
            ServerEvent::TeamList {
                teams: vec![RuntimeTeamInfo {
                    id: "team-1".into(),
                    name: "Alpha".into(),
                    session_id: "s-1".into(),
                    lead: Some("lead".into()),
                    member_count: 3,
                }],
            },
        )
        .unwrap();

        reduce(
            &mut snap,
            ServerEvent::TeamMemberAdded {
                team_id: "team-1".into(),
                member: RuntimeTeamMemberInfo {
                    name: "worker-2".into(),
                    agent: "executor".into(),
                    status: "running".into(),
                },
            },
        )
        .unwrap();

        assert_eq!(snap.teams.by_id["team-1"]["member_count"].as_u64(), Some(4));

        reduce(
            &mut snap,
            ServerEvent::TeamMemberDropped {
                team_id: "team-1".into(),
                member: "worker-2".into(),
            },
        )
        .unwrap();

        assert_eq!(snap.teams.by_id["team-1"]["member_count"].as_u64(), Some(3));
    }

    #[test]
    fn turn_ready_does_not_mutate_snapshot() {
        let mut snap = SessionView {
            session_id: Some("s-1".into()),
            daemon: DaemonSnapshot {
                connected: true,
                status: "ready".into(),
                ..Default::default()
            },
            ..Default::default()
        };

        // Snapshot state before the event.
        let status_before = snap.daemon.status.clone();

        reduce(
            &mut snap,
            ServerEvent::TurnReady {
                session_id: "s-1".into(),
            },
        )
        .unwrap();

        // TurnReady is a signal-only event; it must not alter snapshot state.
        assert_eq!(snap.daemon.status, status_before);
        assert_eq!(snap.session_id, Some("s-1".into()));
    }

    fn job(id: &str, status: JobStatus, started_at: u64) -> JobInfo {
        JobInfo {
            id: id.into(),
            command: format!("cmd {id}"),
            status,
            exit_code: None,
            signal: None,
            started_at,
            finished_at: None,
            log_path: format!("/logs/{id}.log"),
            log_bytes: 0,
            cwd: None,
        }
    }

    fn reduce_one(snap: &mut SessionView, event: ServerEvent) {
        reduce(snap, event).unwrap();
    }

    #[test]
    fn a_rename_and_an_export_are_confirmed_in_the_transcript() {
        let mut snap = SessionView::default();
        reduce_one(
            &mut snap,
            ServerEvent::SessionRenamed {
                session_id: "s-1".into(),
                title: "Release prep".into(),
            },
        );
        reduce_one(
            &mut snap,
            ServerEvent::SessionExported {
                session_id: "s-1".into(),
                path: "/w/out.md".into(),
            },
        );
        let texts: Vec<String> = snap
            .transcript
            .messages
            .iter()
            .map(transcript_text)
            .collect();
        assert_eq!(
            texts,
            vec![
                "Session renamed\nRelease prep",
                "Session exported\n/w/out.md"
            ]
        );
        let ContentBlock::CommandNotice {
            command, status, ..
        } = &snap.transcript.messages[1].content[0]
        else {
            panic!("a typed answer");
        };
        assert_eq!(command.as_deref(), Some("/export"));
        assert_eq!(*status, Some(CommandStatus::Ok));
    }

    #[test]
    fn closing_some_other_session_does_not_touch_this_view() {
        let mut snap = SessionView {
            session_id: Some("mine".into()),
            ..Default::default()
        };
        snap.daemon.status = "ready".into();
        reduce_one(
            &mut snap,
            ServerEvent::SessionClosed {
                session_id: "other".into(),
            },
        );
        assert_eq!(snap.daemon.status, "ready");
        reduce_one(
            &mut snap,
            ServerEvent::SessionClosed {
                session_id: "mine".into(),
            },
        );
        assert_eq!(snap.daemon.status, "session closed");
    }

    #[test]
    fn job_updates_upsert_and_count_the_running_ones() {
        let mut snap = SessionView::default();
        reduce_one(
            &mut snap,
            ServerEvent::JobUpdated {
                session_id: "s".into(),
                job: job("job_a", JobStatus::Running, 10),
            },
        );
        reduce_one(
            &mut snap,
            ServerEvent::JobUpdated {
                session_id: "s".into(),
                job: job("job_b", JobStatus::Running, 20),
            },
        );
        assert_eq!(snap.jobs.running_count, 2);

        let mut done = job("job_a", JobStatus::Exited, 10);
        done.exit_code = Some(0);
        reduce_one(
            &mut snap,
            ServerEvent::JobUpdated {
                session_id: "s".into(),
                job: done,
            },
        );
        assert_eq!(snap.jobs.items.len(), 2, "updated in place, not added");
        assert_eq!(snap.jobs.running_count, 1);
    }

    // Regression: the list only ever grew, one entry per job for the life of
    // the client, past what the daemon keeps.
    #[test]
    fn finished_jobs_past_the_daemons_retention_drop_oldest_first() {
        let mut jobs = JobsSnapshot::default();
        jobs.upsert(job("still_running", JobStatus::Running, 1));
        for n in 0..40u64 {
            let mut done = job(&format!("done_{n}"), JobStatus::Exited, 100 + n);
            done.exit_code = Some(0);
            jobs.upsert(done);
        }
        let finished: Vec<&str> = jobs
            .items
            .iter()
            .filter(|j| j.status.is_terminal())
            .map(|j| j.id.as_str())
            .collect();
        assert_eq!(finished.len(), 32);
        assert_eq!(finished.first(), Some(&"done_8"), "the oldest went first");
        assert_eq!(finished.last(), Some(&"done_39"));
        assert!(jobs.items.iter().any(|j| j.id == "still_running"));
        assert_eq!(jobs.running_count, 1);
    }

    #[test]
    fn a_detach_ack_for_a_session_already_left_changes_no_status() {
        let mut snap = SessionView {
            session_id: Some("new".into()),
            ..SessionView::default()
        };
        snap.daemon.status = "ready".into();
        reduce_one(
            &mut snap,
            ServerEvent::DetachAcknowledged {
                session_id: "old".into(),
            },
        );
        assert_eq!(snap.daemon.status, "ready");
        reduce_one(
            &mut snap,
            ServerEvent::DetachAcknowledged {
                session_id: "new".into(),
            },
        );
        assert_eq!(snap.daemon.status, "detached from new");
    }

    #[test]
    fn a_job_list_replaces_what_the_client_knew() {
        let mut snap = SessionView::default();
        reduce_one(
            &mut snap,
            ServerEvent::JobUpdated {
                session_id: "s".into(),
                job: job("stale", JobStatus::Running, 1),
            },
        );
        reduce_one(
            &mut snap,
            ServerEvent::JobList {
                session_id: "s".into(),
                jobs: vec![job("job_x", JobStatus::Running, 5)],
            },
        );
        let ids: Vec<&str> = snap.jobs.items.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(ids, vec!["job_x"]);
        assert_eq!(snap.jobs.running_count, 1);
    }

    fn question(id: &str, session: &str) -> rb_schema::question::Question {
        rb_schema::question::Question {
            id: id.into(),
            session_id: Some(session.into()),
            kind: rb_schema::question::QuestionKind::Plugin,
            title: "t".into(),
            body: String::new(),
            options: vec![rb_schema::question::QuestionOption::new("a", "A")],
            default: "a".into(),
            source: None,
            fields: Vec::new(),
            url: None,
            items: Vec::new(),
        }
    }

    #[test]
    fn questions_wait_until_closed_and_an_attach_starts_the_list_again() {
        let mut snap = SessionView {
            session_id: Some("s".into()),
            ..SessionView::default()
        };
        reduce_one(
            &mut snap,
            ServerEvent::Question {
                question: question("q-1", "s"),
            },
        );
        reduce_one(
            &mut snap,
            ServerEvent::Question {
                question: question("q-2", "s"),
            },
        );
        // Shown again (an attach of another connection) it is not doubled.
        reduce_one(
            &mut snap,
            ServerEvent::Question {
                question: question("q-1", "s"),
            },
        );
        // Another session's question is not this view's.
        reduce_one(
            &mut snap,
            ServerEvent::Question {
                question: question("q-3", "other"),
            },
        );
        let ids = |snap: &SessionView| -> Vec<String> {
            snap.questions.iter().map(|q| q.id.clone()).collect()
        };
        assert_eq!(ids(&snap), ["q-1", "q-2"]);
        reduce_one(
            &mut snap,
            ServerEvent::QuestionClosed {
                id: "q-1".into(),
                session_id: Some("s".into()),
                choice: None,
            },
        );
        assert_eq!(ids(&snap), ["q-2"]);
        reduce_one(
            &mut snap,
            ServerEvent::AttachAccepted {
                earlier: 0,
                permission_mode: None,
                mode_stamp: None,
                session_id: "s".into(),
                transcript: vec![],
                is_input_owner: true,
                provider: None,
                model: None,
                reasoning_effort: None,
                plugins: None,
                project: None,
            },
        );
        assert!(
            snap.questions.is_empty(),
            "the attach reply lists them again"
        );
    }

    #[test]
    fn opening_or_attaching_to_a_session_clears_the_jobs() {
        let mut snap = SessionView::default();
        snap.jobs.upsert(job("job_a", JobStatus::Running, 1));
        reduce_one(
            &mut snap,
            ServerEvent::AttachAccepted {
                earlier: 0,
                permission_mode: None,
                mode_stamp: None,
                session_id: "s2".into(),
                transcript: vec![],
                is_input_owner: true,
                provider: None,
                model: None,
                reasoning_effort: None,
                plugins: None,
                project: None,
            },
        );
        assert!(snap.jobs.items.is_empty());
        assert_eq!(snap.jobs.running_count, 0);
    }

    #[test]
    fn the_jobs_view_lists_running_first_then_newest_first() {
        let mut jobs = JobsSnapshot::default();
        jobs.replace(vec![
            job("old_done", JobStatus::Exited, 10),
            job("run_old", JobStatus::Running, 20),
            job("new_done", JobStatus::Killed, 40),
            job("run_new", JobStatus::Running, 30),
        ]);
        let order: Vec<&str> = jobs.display_order().iter().map(|j| j.id.as_str()).collect();
        assert_eq!(order, vec!["run_new", "run_old", "new_done", "old_done"]);
    }

    fn plugin(name: &str) -> rb_schema::plugin::PluginInfo {
        serde_json::from_value(serde_json::json!({
            "name": name, "version": "1.0.0", "origin": {"kind": "session"},
            "root": "/p", "enabled": true
        }))
        .unwrap()
    }

    fn opened(id: &str, plugins: Option<Vec<rb_schema::plugin::PluginInfo>>) -> ServerEvent {
        ServerEvent::SessionOpened {
            earlier: 0,
            session_id: id.into(),
            messages: vec![],
            permission_mode: "regular".into(),
            mode_stamp: None,
            usage_total: Usage::default(),
            last_context_tokens: 0,
            session_cost: None,
            working_dir: None,
            provider: None,
            model: None,
            reasoning_effort: None,
            context_window: None,
            config_paths: vec![],
            plugins,
            project: None,
        }
    }

    #[test]
    fn the_view_holds_the_plugin_set_of_the_session_it_shows() {
        let mut snap = SessionView::default();
        reduce_one(
            &mut snap,
            opened("s1", Some(vec![plugin("a"), plugin("b")])),
        );
        assert_eq!(snap.plugin_set.len(), 2);

        // A daemon that does not report plugins leaves the view with none.
        reduce_one(&mut snap, opened("s2", None));
        assert!(snap.plugin_set.is_empty());

        // An attach carries the set of the session attached to.
        reduce_one(
            &mut snap,
            ServerEvent::AttachAccepted {
                earlier: 0,
                permission_mode: None,
                mode_stamp: None,
                session_id: "s3".into(),
                transcript: vec![],
                is_input_owner: false,
                provider: None,
                model: None,
                reasoning_effort: None,
                plugins: Some(vec![plugin("c")]),
                project: None,
            },
        );
        assert_eq!(snap.plugin_set[0].name, "c");

        // An answer to `ListPlugins` for this session replaces the set. One
        // for another session, or for no session, does not.
        reduce_one(
            &mut snap,
            ServerEvent::PluginList {
                session_id: Some("s3".into()),
                plugins: vec![plugin("d")],
            },
        );
        assert_eq!(snap.plugin_set[0].name, "d");
        for session_id in [Some("other".to_string()), None] {
            reduce_one(
                &mut snap,
                ServerEvent::PluginList {
                    session_id,
                    plugins: vec![plugin("x")],
                },
            );
        }
        assert_eq!(snap.plugin_set[0].name, "d");
    }

    #[test]
    fn an_attach_replaces_the_project_config_with_the_sessions_own() {
        let project = || rb_schema::plugin::ProjectConfig {
            root: "/p".into(),
            trusted: true,
            files: [("/p/.rustbucket/init.lua".to_string(), "x = 1".to_string())].into(),
        };
        let attach = |id: &str, project| ServerEvent::AttachAccepted {
            earlier: 0,
            permission_mode: None,
            mode_stamp: None,
            session_id: id.into(),
            transcript: vec![],
            is_input_owner: false,
            provider: None,
            model: None,
            reasoning_effort: None,
            plugins: None,
            project,
        };
        let mut snap = SessionView::default();
        reduce_one(&mut snap, attach("a", Some(project())));
        assert_eq!(snap.project_config, Some(project()));
        // A plain session has no project layer, so A's must not stay.
        reduce_one(&mut snap, attach("b", None));
        assert_eq!(snap.project_config, None);
    }

    fn payload(
        session: Option<&str>,
        plugin: &str,
        name: &str,
        value: serde_json::Value,
    ) -> ServerEvent {
        ServerEvent::Plugin {
            session_id: session.map(str::to_string),
            plugin: plugin.into(),
            name: name.into(),
            payload: value,
        }
    }

    #[test]
    fn the_view_keeps_the_latest_payload_per_plugin_and_name() {
        let mut snap = SessionView::default();
        reduce_one(&mut snap, opened("s1", None));
        reduce_one(
            &mut snap,
            payload(Some("s1"), "todo", "items", serde_json::json!([1])),
        );
        reduce_one(
            &mut snap,
            payload(Some("s1"), "todo", "items", serde_json::json!([1, 2])),
        );
        reduce_one(
            &mut snap,
            payload(Some("s1"), "todo", "count", serde_json::json!(2)),
        );
        reduce_one(
            &mut snap,
            payload(Some("s1"), "git", "branch", serde_json::json!("main")),
        );
        assert_eq!(snap.plugins["todo"]["items"], serde_json::json!([1, 2]));
        assert_eq!(snap.plugins["todo"]["count"], serde_json::json!(2));
        assert_eq!(snap.plugins["git"]["branch"], serde_json::json!("main"));

        // A payload of another session is not this session's.
        reduce_one(
            &mut snap,
            payload(Some("s2"), "todo", "items", serde_json::json!("x")),
        );
        assert_eq!(snap.plugins["todo"]["items"], serde_json::json!([1, 2]));

        // One from the daemon's own VM, for every client, is kept.
        reduce_one(
            &mut snap,
            payload(None, "notify", "count", serde_json::json!(3)),
        );
        assert_eq!(snap.plugins["notify"]["count"], serde_json::json!(3));

        // Null takes the name away, and the plugin with its last name.
        reduce_one(
            &mut snap,
            payload(Some("s1"), "todo", "count", serde_json::Value::Null),
        );
        assert!(!snap.plugins["todo"].contains_key("count"));
        reduce_one(
            &mut snap,
            payload(Some("s1"), "git", "branch", serde_json::Value::Null),
        );
        assert!(!snap.plugins.contains_key("git"));
    }

    #[test]
    fn the_view_drops_the_payloads_when_a_session_opens_or_is_attached() {
        let mut snap = SessionView::default();
        reduce_one(&mut snap, opened("s1", None));
        reduce_one(
            &mut snap,
            payload(Some("s1"), "todo", "items", serde_json::json!([1])),
        );
        reduce_one(&mut snap, opened("s2", None));
        assert!(snap.plugins.is_empty(), "the new session has its own");

        reduce_one(
            &mut snap,
            payload(Some("s2"), "todo", "items", serde_json::json!([2])),
        );
        reduce_one(
            &mut snap,
            ServerEvent::AttachAccepted {
                earlier: 0,
                permission_mode: None,
                mode_stamp: None,
                session_id: "s2".into(),
                transcript: vec![],
                is_input_owner: false,
                provider: None,
                model: None,
                reasoning_effort: None,
                plugins: None,
                project: None,
            },
        );
        assert!(snap.plugins.is_empty(), "the daemon sends the set again");
        reduce_one(
            &mut snap,
            payload(Some("s2"), "todo", "items", serde_json::json!([3])),
        );
        assert_eq!(snap.plugins["todo"]["items"], serde_json::json!([3]));
    }

    #[test]
    fn a_resumed_stream_keeps_the_payloads_and_a_resync_drops_them() {
        let mut snap = SessionView::default();
        reduce_one(&mut snap, opened("s1", None));
        reduce_one(
            &mut snap,
            payload(Some("s1"), "todo", "items", serde_json::json!([1])),
        );
        let subscribed = |replayed| ServerEvent::Subscribed {
            earlier: 0,
            permission_mode: None,
            mode_stamp: None,
            session_id: "s1".into(),
            is_input_owner: true,
            provider: None,
            model: None,
            reasoning_effort: None,
            replayed,
            transcript: vec![],
            last_seq: 9,
            plugins: None,
            project: None,
        };
        reduce_one(&mut snap, subscribed(true));
        assert_eq!(snap.plugins["todo"]["items"], serde_json::json!([1]));
        reduce_one(&mut snap, subscribed(false));
        assert!(snap.plugins.is_empty());
    }

    #[test]
    fn a_subscribe_from_an_older_daemon_keeps_the_project_config() {
        let mut snap = SessionView::default();
        reduce_one(&mut snap, opened("s1", Some(vec![plugin("todo")])));
        let project = rb_schema::plugin::ProjectConfig {
            root: "/work".into(),
            trusted: true,
            files: Default::default(),
        };
        snap.project_config = Some(project.clone());
        let subscribed = |plugins, project| ServerEvent::Subscribed {
            earlier: 0,
            permission_mode: None,
            mode_stamp: None,
            session_id: "s1".into(),
            is_input_owner: true,
            provider: None,
            model: None,
            reasoning_effort: None,
            replayed: true,
            transcript: vec![],
            last_seq: 9,
            plugins,
            project,
        };
        reduce_one(&mut snap, subscribed(None, None));
        assert_eq!(snap.project_config.as_ref(), Some(&project));
        assert_eq!(snap.plugin_set.len(), 1);
        reduce_one(&mut snap, subscribed(Some(vec![]), None));
        assert_eq!(snap.project_config, None);
    }

    #[test]
    fn the_plugin_set_and_the_payloads_have_their_own_names_in_the_view_json() {
        let mut snap = SessionView::default();
        reduce_one(&mut snap, opened("s1", Some(vec![plugin("todo")])));
        reduce_one(
            &mut snap,
            payload(Some("s1"), "todo", "items", serde_json::json!([1])),
        );
        let json = serde_json::to_value(&snap).unwrap();
        assert_eq!(json["plugins"]["todo"]["items"], serde_json::json!([1]));
        assert_eq!(json["plugin_set"][0]["name"], "todo");
    }

    #[test]
    fn a_plugin_reply_changes_nothing_in_the_view() {
        let mut snap = SessionView::default();
        reduce_one(&mut snap, opened("s1", None));
        reduce_one(
            &mut snap,
            ServerEvent::PluginReply {
                id: 1,
                plugin: "todo".into(),
                method: "toggle".into(),
                result: serde_json::json!(true),
                error: None,
            },
        );
        assert!(snap.plugins.is_empty());
    }

    fn approval(id: &str, served: bool) -> BatchApprovalItem {
        BatchApprovalItem {
            tool_use_id: None,
            grants: None,
            cwd: None,
            approval_id: id.into(),
            tool_name: "shell".into(),
            args: serde_json::json!({"command": id}),
            reason: String::new(),
            mode: String::new(),
            matched_rules: vec![],
            has_preview: false,
            preview: None,
            choices: Vec::new(),
            editable: None,
            served,
            auto_review: None,
        }
    }

    /// The auto reviewer's notices become lines of the transcript, worded
    /// from the typed notice: a failed review as an error, a pause as a
    /// warning, the resumption as done.
    #[test]
    fn auto_review_notices_are_transcript_lines() {
        use rb_schema::event::AutoReviewNotice;
        let mut snap = SessionView::default();
        for notice in [
            AutoReviewNotice::Failed {
                provider: "openai-chatgpt".into(),
                model: "gpt-5.6-sol".into(),
                attempts: vec!["timeout".into(), "HTTP 429".into(), "timeout".into()],
            },
            AutoReviewNotice::Paused {
                failures: 3,
                retry_in_secs: 60,
            },
            AutoReviewNotice::Resumed,
        ] {
            reduce(&mut snap, ServerEvent::AutoReviewNotice { notice }).unwrap();
        }
        let lines: Vec<(Option<CommandStatus>, String)> = snap
            .transcript
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::CommandNotice { status, lines, .. } => {
                    Some((*status, lines.join("\n")))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            lines,
            vec![
                (
                    Some(CommandStatus::Err),
                    "Auto review with openai-chatgpt/gpt-5.6-sol failed 3 times (timeout, HTTP 429, timeout). Asking you instead.".to_string()
                ),
                (
                    Some(CommandStatus::Warn),
                    "Auto review paused after 3 failed reviews in a row. Calls ask you until the next one after 60\u{a0}s tries the reviewer again.".to_string()
                ),
                (
                    Some(CommandStatus::Ok),
                    "Auto review resumed: the reviewer answered again.".to_string()
                ),
            ]
        );
    }

    /// The auto reviewer's data reaches the card's view whole, and a view
    /// round-trips it: absent from a snapshot written before the field, and
    /// left out when there is none.
    #[test]
    fn the_auto_review_reaches_the_view_and_round_trips() {
        use rb_schema::approval::{AutoReviewOutcome, AutoReviewSummary};
        let review = AutoReviewSummary {
            outcome: AutoReviewOutcome::Deferred,
            cause: "uncertain".into(),
            cause_text: "the reviewer wants your decision and gave no reason".into(),
            explanation: Some("the owner never asked for a fetch".into()),
            attempts: Vec::new(),
            permission_reason: None,
            provider: "openai-chatgpt".into(),
            model: "gpt-5.6-sol".into(),
            elapsed_ms: 3120,
        };
        let mut snap = SessionView::default();
        let mut item = approval("a", false);
        item.auto_review = Some(review.clone());
        ask(&mut snap, "s", vec![item, approval("b", false)]);
        let cards = &snap.approval.batch;
        assert_eq!(cards[0].auto_review.as_ref(), Some(&review));
        assert_eq!(cards[1].auto_review, None);

        let json = serde_json::to_value(&cards[0]).unwrap();
        assert_eq!(json["auto_review"]["outcome"], "deferred");
        let back: ApprovalRequestView = serde_json::from_value(json).unwrap();
        assert_eq!(back.auto_review, Some(review));
        let none = serde_json::to_value(&cards[1]).unwrap();
        assert!(none.get("auto_review").is_none(), "left out when absent");
        let mut old = none;
        old.as_object_mut().unwrap().remove("auto_review");
        let loaded: ApprovalRequestView = serde_json::from_value(old).unwrap();
        assert_eq!(loaded.auto_review, None, "an old snapshot loads");
    }

    fn ask(snap: &mut SessionView, session: &str, items: Vec<BatchApprovalItem>) {
        reduce_one(
            snap,
            ServerEvent::BatchApprovalRequested {
                session_id: session.into(),
                items,
                held_allow: vec![],
            },
        );
    }

    fn cards(snap: &SessionView) -> Vec<&str> {
        snap.approval
            .batch
            .iter()
            .map(|card| card.approval_id.as_str())
            .collect()
    }

    #[test]
    fn resolving_an_approval_removes_only_the_named_cards_of_that_session() {
        let mut snap = SessionView::default();
        ask(&mut snap, "s", vec![approval("turn", false)]);
        ask(
            &mut snap,
            "s",
            vec![approval("child-a", true), approval("child-b", true)],
        );
        reduce_one(
            &mut snap,
            ServerEvent::BatchApprovalResolved {
                session_id: "other".into(),
                approval_ids: vec!["child-a".into()],
            },
        );
        assert_eq!(cards(&snap), ["turn", "child-a", "child-b"]);
        reduce_one(
            &mut snap,
            ServerEvent::BatchApprovalResolved {
                session_id: "s".into(),
                approval_ids: vec!["child-a".into()],
            },
        );
        assert_eq!(cards(&snap), ["turn", "child-b"]);
    }

    #[test]
    fn approvals_of_served_calls_add_to_the_cards_and_do_not_replace_them() {
        let mut snap = SessionView::default();
        ask(&mut snap, "s", vec![approval("a", true)]);
        ask(&mut snap, "s", vec![approval("b", true)]);
        assert_eq!(cards(&snap), ["a", "b"]);
        assert!(snap.approval.batch.iter().all(|card| card.served));

        // Shown again, as the attach of a client that missed the first
        // events does: no card twice.
        ask(
            &mut snap,
            "s",
            vec![approval("a", true), approval("b", true)],
        );
        assert_eq!(cards(&snap), ["a", "b"]);
    }

    #[test]
    fn a_turns_batch_replaces_the_turns_cards_and_keeps_the_served_ones() {
        let mut snap = SessionView::default();
        ask(&mut snap, "s", vec![approval("t1", false)]);
        ask(&mut snap, "s", vec![approval("a", true)]);
        // The turn's card stays in front of the served one.
        assert_eq!(cards(&snap), ["t1", "a"]);

        ask(&mut snap, "s", vec![approval("t2", false)]);
        assert_eq!(cards(&snap), ["t2", "a"], "t1 was replaced, a was not");

        // A served approval that came first is not dropped by a turn that
        // pauses after it.
        let mut snap = SessionView::default();
        ask(&mut snap, "s", vec![approval("a", true)]);
        ask(&mut snap, "s", vec![approval("t1", false)]);
        assert_eq!(cards(&snap), ["t1", "a"]);
    }

    #[test]
    fn mode_publications_reordered_across_open_reload_and_reconnect() {
        use rb_ipc::ModeStamp;
        let stamp = |incarnation: &str, revision| ModeStamp {
            incarnation: incarnation.into(),
            revision,
        };
        let open = |session: &str, mode: &str, authority: Option<ModeStamp>| {
            let mut event = opened(session, None);
            if let ServerEvent::SessionOpened {
                permission_mode,
                mode_stamp,
                messages,
                ..
            } = &mut event
            {
                *permission_mode = mode.into();
                *mode_stamp = authority;
                *messages = vec![rb_ipc::TranscriptMessage::system_text("snapshot")];
            }
            event
        };
        let mut view = SessionView::default();
        reduce_one(
            &mut view,
            ServerEvent::PermissionModeChanged {
                mode: "plan".into(),
                session_id: Some("s".into()),
                mode_stamp: Some(stamp("daemon-a", 3)),
            },
        );
        reduce_one(&mut view, open("s", "custom", Some(stamp("daemon-a", 1))));
        assert_eq!(view.permission.current_mode.as_deref(), Some("plan"));
        let mut view = SessionView::default();
        reduce_one(&mut view, open("s", "custom", Some(stamp("daemon-a", 1))));
        reduce_one(
            &mut view,
            ServerEvent::PermissionModeChanged {
                mode: "plan".into(),
                session_id: Some("s".into()),
                mode_stamp: Some(stamp("daemon-a", 3)),
            },
        );
        reduce_one(&mut view, open("s", "custom", Some(stamp("daemon-a", 1))));
        assert_eq!(
            view.transcript.messages.len(),
            1,
            "the delayed open still resets the transcript"
        );
        reduce_one(
            &mut view,
            ServerEvent::PermissionsReloaded {
                session_id: "s".into(),
                mode: "custom".into(),
                mode_stamp: Some(stamp("daemon-a", 2)),
                config_paths: vec![],
            },
        );
        assert_eq!(view.permission.current_mode.as_deref(), Some("plan"));
        reduce_one(
            &mut view,
            ServerEvent::PermissionModeChanged {
                mode: "custom".into(),
                session_id: None,
                mode_stamp: None,
            },
        );
        assert_eq!(view.permission.current_mode.as_deref(), Some("plan"));
        // A restarted daemon can use a smaller revision. An old socket's
        // reload cannot then reclaim the new incarnation's authority.
        reduce_one(&mut view, open("s", "regular", Some(stamp("daemon-b", 1))));
        reduce_one(
            &mut view,
            ServerEvent::PermissionsReloaded {
                session_id: "s".into(),
                mode: "custom".into(),
                mode_stamp: Some(stamp("daemon-a", 9)),
                config_paths: vec![],
            },
        );
        assert_eq!(view.permission.current_mode.as_deref(), Some("regular"));
        reduce_one(&mut view, open("s", "custom", Some(stamp("daemon-a", 10))));
        assert_eq!(view.permission.current_mode.as_deref(), Some("regular"));
        reduce_one(
            &mut view,
            open("other", "dangerous", Some(stamp("daemon-a", 1))),
        );
        assert_eq!(view.permission.current_mode.as_deref(), Some("dangerous"));
        reduce_one(
            &mut view,
            ServerEvent::PermissionsReloaded {
                session_id: "s".into(),
                mode: "plan".into(),
                mode_stamp: Some(stamp("daemon-a", 100)),
                config_paths: vec![],
            },
        );
        assert_eq!(view.permission.current_mode.as_deref(), Some("dangerous"));
        reduce_one(
            &mut view,
            ServerEvent::PermissionModeChanged {
                mode: "plan".into(),
                session_id: Some("s".into()),
                mode_stamp: Some(stamp("daemon-a", 101)),
            },
        );
        assert_eq!(view.permission.current_mode.as_deref(), Some("dangerous"));
    }

    /// `/reload` answers with a notice that says what it reloaded and which
    /// files it read.
    #[test]
    fn a_reload_is_answered_with_a_command_notice() {
        let mut snap = SessionView {
            session_id: Some("s".into()),
            ..Default::default()
        };
        reduce_one(
            &mut snap,
            ServerEvent::PermissionsReloaded {
                session_id: "s".into(),
                mode: "plan".into(),
                mode_stamp: None,
                config_paths: vec![
                    "/home/u/init.lua".into(),
                    "/proj/.rustbucket/init.lua".into(),
                ],
            },
        );
        let notice = snap.transcript.messages.last().expect("a notice");
        match &notice.content[0] {
            ContentBlock::CommandNotice {
                command,
                title,
                status,
                lines,
                table,
                ..
            } => {
                assert_eq!(command.as_deref(), Some("/reload"));
                assert_eq!(
                    title.as_deref(),
                    Some("Reloaded config, plugins and permissions")
                );
                assert_eq!(*status, Some(CommandStatus::Ok));
                assert_eq!(lines, &vec!["permission mode: plan".to_string()]);
                assert_eq!(table.len(), 2);
                assert_eq!(table[0].desc, "/home/u/init.lua");
            }
            other => panic!("expected a command notice, got {other:?}"),
        }
    }

    #[test]
    fn attach_and_subscribe_establish_mode_authority_without_open() {
        use rb_ipc::ModeStamp;
        let stamp = |incarnation: &str, revision| ModeStamp {
            incarnation: incarnation.into(),
            revision,
        };
        let changed = |session: &str, mode: &str, incarnation: &str, revision| {
            ServerEvent::PermissionModeChanged {
                session_id: Some(session.into()),
                mode: mode.into(),
                mode_stamp: Some(stamp(incarnation, revision)),
            }
        };
        let attached =
            |session: &str, mode: &str, incarnation: &str, revision| ServerEvent::AttachAccepted {
                earlier: 0,
                session_id: session.into(),
                permission_mode: Some(mode.into()),
                mode_stamp: Some(stamp(incarnation, revision)),
                transcript: vec![],
                is_input_owner: false,
                provider: None,
                model: None,
                reasoning_effort: None,
                plugins: None,
                project: None,
            };
        let subscribed =
            |mode: &str, incarnation: &str, revision, replayed| ServerEvent::Subscribed {
                earlier: 0,
                session_id: "b".into(),
                permission_mode: Some(mode.into()),
                mode_stamp: Some(stamp(incarnation, revision)),
                transcript: vec![],
                is_input_owner: false,
                provider: None,
                model: None,
                reasoning_effort: None,
                last_seq: 0,
                plugins: None,
                project: None,
                replayed,
            };
        let mut view = SessionView::default();
        reduce_one(&mut view, changed("a", "plan", "first", 20));
        reduce_one(&mut view, attached("b", "dangerous", "first", 1));
        assert_eq!(view.permission.current_mode.as_deref(), Some("dangerous"));
        reduce_one(&mut view, changed("b", "plan", "first", 3));
        reduce_one(&mut view, attached("b", "dangerous", "first", 1));
        for replayed in [false, true] {
            reduce_one(&mut view, subscribed("dangerous", "first", 2, replayed));
            reduce_one(&mut view, subscribed("dangerous", "first", 3, replayed));
        }
        assert_eq!(view.permission.current_mode.as_deref(), Some("plan"));
        reduce_one(&mut view, subscribed("regular", "restart", 1, true));
        assert_eq!(view.permission.current_mode.as_deref(), Some("regular"));
        reduce_one(&mut view, changed("b", "dangerous", "restart", 2));
        reduce_one(&mut view, changed("b", "plan", "first", 30));
        reduce_one(&mut view, attached("b", "plan", "first", 31));
        reduce_one(&mut view, subscribed("plan", "first", 32, false));
        reduce_one(
            &mut view,
            ServerEvent::StatusChanged {
                status: StatusSnapshot {
                    mode: "plan".into(),
                    ..Default::default()
                },
            },
        );
        assert_eq!(view.permission.current_mode.as_deref(), Some("dangerous"));
        assert_eq!(view.status.mode, "dangerous");

        // Missing fields on old daemons remain readable; same-session legacy
        // snapshots cannot remove stamped authority, unrelated ones reset it.
        let legacy = |session| {
            serde_json::from_value(serde_json::json!({
                "AttachAccepted": { "session_id": session,
                "transcript": [], "is_input_owner": false }
            }))
            .unwrap()
        };
        reduce_one(&mut view, legacy("b"));
        assert_eq!(view.permission.current_mode.as_deref(), Some("dangerous"));
        reduce_one(&mut view, legacy("legacy"));
        reduce_one(
            &mut view,
            ServerEvent::PermissionModeChanged {
                session_id: Some("legacy".into()),
                mode: "regular".into(),
                mode_stamp: None,
            },
        );
        assert_eq!(view.permission.current_mode.as_deref(), Some("regular"));
    }

    #[test]
    fn the_cards_belong_to_one_session() {
        let mut snap = SessionView::default();
        ask(&mut snap, "old", vec![approval("a", true)]);
        ask(&mut snap, "new", vec![approval("b", true)]);
        assert_eq!(cards(&snap), ["b"]);
        assert_eq!(snap.approval.batch[0].session_id, "new");
    }

    fn numbered(range: std::ops::Range<usize>) -> Vec<TranscriptMessage> {
        range
            .map(|n| {
                let mut message = TranscriptMessage::user_text(format!("m{n}"));
                message.id = format!("m{n}");
                message
            })
            .collect()
    }

    fn page(before: &str, range: std::ops::Range<usize>) -> ServerEvent {
        ServerEvent::TranscriptPage {
            session_id: "s".into(),
            before: before.into(),
            earlier: range.start,
            messages: numbered(range),
            missing: false,
        }
    }

    #[test]
    fn a_paged_spawn_card_replaces_only_its_synthetic_start_notice() {
        let mut view = SessionView {
            session_id: Some("s".into()),
            ..SessionView::default()
        };
        view.transcript.messages = numbered(1..2);
        view.transcript.earlier = 1;
        for parent_tool_use_id in [Some("page-call".into()), None] {
            reduce(
                &mut view,
                ServerEvent::ChildSpawned {
                    parent_session_id: "s".into(),
                    child_session_id: "run".into(),
                    agent: "explore".into(),
                    focus: Some("Same title".into()),
                    parent_tool_use_id,
                    surface: Default::default(),
                },
            )
            .unwrap();
        }
        let standalone = view.transcript.messages[2].clone();
        let card = TranscriptMessage::new(
            rb_ipc::Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "page-call".into(),
                name: "spawn".into(),
                input: serde_json::json!({}),
                preview: None,
            }],
        );
        reduce(
            &mut view,
            ServerEvent::TranscriptPage {
                session_id: "s".into(),
                before: "m1".into(),
                messages: vec![card.clone()],
                earlier: 0,
                missing: false,
            },
        )
        .unwrap();
        assert_eq!(view.transcript.messages[0], card);
        assert_eq!(view.transcript.messages[2], standalone);
        assert_eq!(view.transcript.messages.len(), 3);
        assert_eq!(view.transcript.child_start_notices.len(), 1);
    }

    #[test]
    fn pages_go_in_front_until_the_transcript_is_whole() {
        let mut view = SessionView::default();
        reduce(
            &mut view,
            ServerEvent::AttachAccepted {
                session_id: "s".into(),
                permission_mode: None,
                mode_stamp: None,
                transcript: numbered(7..10),
                earlier: 7,
                is_input_owner: true,
                provider: None,
                model: None,
                reasoning_effort: None,
                plugins: None,
                project: None,
            },
        )
        .unwrap();
        assert_eq!(view.transcript.earlier, 7);
        // A page that does not end where the client's transcript begins, or
        // that another session sent, changes nothing.
        reduce(&mut view, page("m8", 5..8)).unwrap();
        reduce(
            &mut view,
            ServerEvent::TranscriptPage {
                session_id: "other".into(),
                before: "m7".into(),
                messages: numbered(4..7),
                earlier: 4,
                missing: false,
            },
        )
        .unwrap();
        reduce(
            &mut view,
            ServerEvent::TranscriptPage {
                session_id: "s".into(),
                before: "m7".into(),
                messages: Vec::new(),
                earlier: 0,
                missing: true,
            },
        )
        .unwrap();
        assert_eq!(view.transcript.messages, numbered(7..10));
        reduce(&mut view, page("m7", 4..7)).unwrap();
        reduce(&mut view, page("m4", 0..4)).unwrap();
        assert_eq!(view.transcript.messages, numbered(0..10));
        assert_eq!(view.transcript.earlier, 0);
        // A page that answers a request made before a rewind is dropped.
        reduce(
            &mut view,
            ServerEvent::SessionRewound {
                session_id: "s".into(),
                revision: 2,
                removed_messages: 6,
                messages: numbered(3..4),
                earlier: 3,
                permission_mode: "regular".into(),
                mode_stamp: None,
                usage_total: Usage::default(),
                last_context_tokens: 0,
                session_cost: None,
                provider: "p".into(),
                model: "m".into(),
                reasoning_effort: None,
                context_window: None,
                code: None,
                notice: None,
            },
        )
        .unwrap();
        reduce(&mut view, page("m4", 0..4)).unwrap();
        assert_eq!(view.transcript.earlier, 3);
        assert_eq!(view.transcript.messages[0].id, "m3");
    }

    fn spend(at_ms: u64, model: &str, cost_usd: Option<f64>) -> rb_schema::usage::ResponseSpend {
        rb_schema::usage::ResponseSpend {
            at_ms,
            provider: "test".into(),
            model: model.into(),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 2,
                ..Default::default()
            },
            cost_usd,
        }
    }

    fn usage_updated(spend: rb_schema::usage::ResponseSpend) -> ServerEvent {
        ServerEvent::UsageUpdated {
            turn: Usage {
                input_tokens: 10,
                output_tokens: 2,
                ..Default::default()
            },
            session_total: Usage {
                input_tokens: 10,
                output_tokens: 2,
                ..Default::default()
            },
            last_context_tokens: 40,
            session_cost: spend.cost_usd,
            breakdown: None,
            spend: Some(spend),
        }
    }

    #[test]
    fn a_response_appends_its_spend_row_and_the_report_replaces_the_ledger() {
        let mut view = SessionView::default();
        reduce(&mut view, usage_updated(spend(1, "a", Some(0.01)))).unwrap();
        reduce(&mut view, usage_updated(spend(2, "a", Some(0.02)))).unwrap();
        assert_eq!(view.cost.session_cost, Some(0.02));
        assert_eq!(
            view.cost
                .turns
                .iter()
                .map(|row| row.at_ms)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        // The report the command asked for is the daemon's own ledger, so it
        // replaces what the view pieced together, unpriced rows and all.
        reduce(
            &mut view,
            ServerEvent::CostReport {
                session_id: "s".into(),
                turns: vec![spend(7, "b", None), spend(8, "b", None)],
                models: Vec::new(),
                session_cost: None,
            },
        )
        .unwrap();
        assert_eq!(
            view.cost
                .turns
                .iter()
                .map(|row| row.at_ms)
                .collect::<Vec<_>>(),
            vec![7, 8]
        );
        assert_eq!(view.cost.session_cost, None);
        assert!(view.cost.models.is_empty());
    }

    #[test]
    fn the_cost_view_holds_the_newest_spend_rows_only() {
        let mut view = SessionView::default();
        let over = rb_schema::usage::MAX_SPEND_ROWS + 5;
        for at in 1..=over {
            reduce(&mut view, usage_updated(spend(at as u64, "a", Some(0.01)))).unwrap();
        }
        assert_eq!(view.cost.turns.len(), rb_schema::usage::MAX_SPEND_ROWS);
        assert_eq!(view.cost.turns.first().unwrap().at_ms, 6);
        assert_eq!(view.cost.turns.last().unwrap().at_ms, over as u64);
    }

    #[test]
    fn opening_a_session_starts_an_empty_ledger() {
        let mut view = SessionView::default();
        reduce(&mut view, usage_updated(spend(1, "a", Some(0.01)))).unwrap();
        assert_eq!(view.cost.turns.len(), 1);
        reduce(
            &mut view,
            ServerEvent::SessionOpened {
                earlier: 0,
                session_id: "s2".into(),
                messages: vec![],
                permission_mode: "regular".into(),
                mode_stamp: None,
                usage_total: Usage::default(),
                last_context_tokens: 0,
                session_cost: Some(0.01),
                working_dir: None,
                provider: None,
                model: None,
                reasoning_effort: None,
                context_window: None,
                config_paths: vec![],
                plugins: None,
                project: None,
            },
        )
        .unwrap();
        assert_eq!(view.cost.turns.len(), 0);
        assert_eq!(view.cost.session_cost, None);
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use rb_ipc::{AgentRunStatus, ClientInfo, ClientKind};

    fn client(id: u64, focus: Option<&str>) -> ClientInfo {
        ClientInfo {
            id,
            kind: ClientKind::Tui,
            name: format!("c{id}"),
            pid: None,
            instance: None,
            attached_at: 1,
            owns_input: id == 1,
            focus: focus.map(str::to_string),
            return_hold: false,
            owner_hold: false,
        }
    }

    fn run(id: &str, parent: &str, alias: &str) -> rb_ipc::RunInfo {
        serde_json::from_value(serde_json::json!({
            "run_id": id,
            "parent_session_id": parent,
            "agent": "explore",
            "status": AgentRunStatus::Running,
            "message": null,
            "alias": alias,
        }))
        .unwrap()
    }

    fn view() -> SessionView {
        SessionView {
            session_id: Some("s1".into()),
            ..Default::default()
        }
    }

    /// The view's copy of the tree and the clients is made of the daemon's
    /// events alone: the list an attach answers with, then each change.
    #[test]
    fn the_clients_and_the_tree_stay_current_from_events() {
        let mut view = view();
        reduce(
            &mut view,
            ServerEvent::ClientList {
                session_id: "s1".into(),
                clients: vec![client(1, None)],
                you: Some(1),
            },
        )
        .unwrap();
        assert_eq!(view.live.you, Some(1));
        reduce(
            &mut view,
            ServerEvent::ClientAttached {
                session_id: "s1".into(),
                client: client(2, None),
            },
        )
        .unwrap();
        reduce(
            &mut view,
            ServerEvent::ClientFocused {
                session_id: "s1".into(),
                client_id: 2,
                focus: Some("c-1".into()),
            },
        )
        .unwrap();
        let rows: Vec<_> = view
            .live
            .clients
            .iter()
            .map(|c| (c.id, c.focus.clone()))
            .collect();
        assert_eq!(rows, [(1, None), (2, Some("c-1".to_string()))]);
        // A client told twice is listed once.
        reduce(
            &mut view,
            ServerEvent::ClientAttached {
                session_id: "s1".into(),
                client: client(2, Some("c-1")),
            },
        )
        .unwrap();
        assert_eq!(view.live.clients.len(), 2);
        reduce(
            &mut view,
            ServerEvent::ClientDetached {
                session_id: "s1".into(),
                client_id: 2,
            },
        )
        .unwrap();
        assert_eq!(view.live.clients.len(), 1);

        // The roster nests into the tree.
        reduce(
            &mut view,
            ServerEvent::RunList {
                runs: vec![
                    run("c-1", "s1", "scout"),
                    run("g-1", "c-1", "digger"),
                    run("c-2", "s1", "writer"),
                ],
            },
        )
        .unwrap();
        let shape: Vec<_> = view
            .live
            .children
            .iter()
            .map(|c| (c.alias.as_str(), c.children.len()))
            .collect();
        assert_eq!(shape, [("scout", 1), ("writer", 0)]);
        assert_eq!(view.live.children[0].children[0].alias, "digger");
    }

    /// The input moves to another client when its owner leaves.
    #[test]
    fn the_input_owner_follows_the_event() {
        let mut view = view();
        reduce(
            &mut view,
            ServerEvent::ClientList {
                session_id: "s1".into(),
                clients: vec![client(1, None), client(2, None)],
                you: Some(2),
            },
        )
        .unwrap();
        reduce(
            &mut view,
            ServerEvent::InputOwnerChanged {
                session_id: "s1".into(),
                client_id: 2,
            },
        )
        .unwrap();
        let owners: Vec<_> = view.live.clients.iter().map(|c| c.owns_input).collect();
        assert_eq!(owners, [false, true]);
    }

    /// Events of another session are not this view's, and a switch of
    /// session starts the lists again.
    #[test]
    fn another_sessions_clients_are_not_this_views() {
        let mut view = view();
        reduce(
            &mut view,
            ServerEvent::ClientList {
                session_id: "s1".into(),
                clients: vec![client(1, None)],
                you: Some(1),
            },
        )
        .unwrap();
        reduce(
            &mut view,
            ServerEvent::ClientAttached {
                session_id: "s9".into(),
                client: client(5, None),
            },
        )
        .unwrap();
        reduce(
            &mut view,
            ServerEvent::ClientDetached {
                session_id: "s9".into(),
                client_id: 1,
            },
        )
        .unwrap();
        assert_eq!(view.live.clients.len(), 1);

        reduce(
            &mut view,
            ServerEvent::AttachAccepted {
                earlier: 0,
                permission_mode: None,
                mode_stamp: None,
                session_id: "s2".into(),
                transcript: vec![],
                is_input_owner: false,
                provider: None,
                model: None,
                reasoning_effort: None,
                plugins: None,
                project: None,
            },
        )
        .unwrap();
        assert!(view.live.clients.is_empty() && view.live.you.is_none());
    }
}
