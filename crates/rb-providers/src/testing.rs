//! Test doubles for code that talks to a provider. Other crates' tests use
//! them, so the module is always compiled.

pub use crate::anthropic::parse_anthropic_sse;
pub use crate::openai::{build_codex_body, parse_codex_sse};

use crate::{
    ChannelStream, Provider, ProviderError, ProviderEvent, ProviderEventStream, ProviderRequest,
    StopReason, Usage,
};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// One item of a scripted stream.
pub type Item = std::result::Result<ProviderEvent, ProviderError>;

/// What one scripted `send` call does.
#[derive(Clone)]
pub enum Script {
    /// `send` itself fails, the way an HTTP error status or a refused
    /// connection does.
    SendFails(ProviderError),
    /// The stream yields these items in order, then ends.
    Stream(Vec<Item>),
    /// The stream never yields anything.
    Hang,
}

/// A provider that plays one script per request, repeating the last one, and
/// records every request it was sent.
pub struct ScriptedProvider {
    scripts: Vec<Script>,
    requests: Mutex<Vec<ProviderRequest>>,
    /// Senders of hung streams, kept open so the streams stay pending and so
    /// a test can watch for the receiving side being dropped.
    hung: Mutex<Vec<mpsc::UnboundedSender<Result<ProviderEvent>>>>,
}

impl ScriptedProvider {
    pub fn new(scripts: Vec<Script>) -> Arc<Self> {
        assert!(!scripts.is_empty(), "a scripted provider needs a script");
        Arc::new(Self {
            scripts,
            requests: Mutex::new(Vec::new()),
            hung: Mutex::new(Vec::new()),
        })
    }

    /// A provider whose every request yields a stream.
    pub fn streams(streams: Vec<Vec<Item>>) -> Arc<Self> {
        Self::new(streams.into_iter().map(Script::Stream).collect())
    }

    /// How many requests were sent.
    pub fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// The requests sent so far, oldest first.
    pub fn requests(&self) -> Vec<ProviderRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// Take the sender of the most recent hung stream.
    pub fn take_hung(&self) -> Option<mpsc::UnboundedSender<Result<ProviderEvent>>> {
        self.hung.lock().unwrap().pop()
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        let call = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request);
            requests.len() - 1
        };
        let script = self.scripts[call.min(self.scripts.len() - 1)].clone();
        let (tx, rx) = mpsc::unbounded_channel();
        match script {
            Script::SendFails(error) => return Err(error.into()),
            Script::Stream(items) => {
                for item in items {
                    let _ = tx.send(item.map_err(anyhow::Error::from));
                }
            }
            Script::Hang => self.hung.lock().unwrap().push(tx),
        }
        Ok(Box::pin(ChannelStream::new(rx)))
    }
}

/// A text delta.
pub fn text(text: &str) -> Item {
    Ok(ProviderEvent::TextDelta {
        text: text.to_string(),
    })
}

/// A normal end of the response.
pub fn stop(usage: Option<Usage>) -> Item {
    Ok(ProviderEvent::MessageStop {
        stop_reason: StopReason::EndTurn,
        usage,
    })
}

/// A complete tool call: start, one argument fragment, stop.
pub fn tool_call(id: &str, name: &str, args: &str) -> Vec<Item> {
    vec![
        Ok(ProviderEvent::ToolUseStart {
            id: id.to_string(),
            name: name.to_string(),
        }),
        Ok(ProviderEvent::ToolUseDelta {
            id: id.to_string(),
            partial_json: args.to_string(),
        }),
        Ok(ProviderEvent::ToolUseStop { id: id.to_string() }),
    ]
}

/// One block of every kind a transcript can hold, each with text that names
/// it (`marker-<type>`), so a test can see where each one went. The match
/// below has no wildcard arm: a block type added later does not compile
/// until it is listed here, and every driver test that walks this list then
/// covers it.
pub fn every_block() -> Vec<rb_schema::transcript::ContentBlock> {
    use rb_schema::job::JobStatus;
    use rb_schema::transcript::{
        AgentNoticeStatus, CompactionTrigger, ContentBlock, ImageRef, MonitorStatus, NoteLifetime,
        OnCompact,
    };
    let blocks = vec![
        ContentBlock::Text {
            text: "marker-text".into(),
        },
        ContentBlock::Thinking {
            text: "marker-thinking".into(),
            signature: Some("sig".into()),
            replay: None,
        },
        ContentBlock::ToolUse {
            id: "call_marker".into(),
            name: "marker-tool_use".into(),
            input: serde_json::json!({}),
            preview: None,
        },
        ContentBlock::ToolResult {
            tool_use_id: "call_marker".into(),
            output: "marker-tool_result".into(),
            is_error: false,
            tool_name: None,
            input: None,
            display: None,
            modified_by: Vec::new(),
            cleared_at: None,
            images: Vec::new(),
        },
        ContentBlock::FileMention {
            path: "a.rs".into(),
            content: "marker-file_mention".into(),
            line_count: 1,
            truncated: false,
            original_bytes: 1,
        },
        ContentBlock::SkillInvocation {
            name: "s".into(),
            args: String::new(),
            prompt: "marker-skill_invocation".into(),
        },
        ContentBlock::MonitorNotice {
            id: "m".into(),
            command: "marker-monitor_notice".into(),
            status: MonitorStatus::Succeeded,
            last_output: None,
            checks: 1,
            elapsed_seconds: 1,
        },
        ContentBlock::Compaction {
            summary: "marker-compaction".into(),
            trigger: CompactionTrigger::Manual,
            first_kept_id: None,
            tokens_before: 0,
            tokens_after: 0,
            summarized_messages: 0,
            files_read: Vec::new(),
            files_modified: Vec::new(),
            model: String::new(),
            preserve: Default::default(),
        },
        ContentBlock::JobNotice {
            id: "j".into(),
            command: "marker-job_notice".into(),
            status: JobStatus::Exited,
            exit_code: Some(0),
            signal: None,
            log_path: "/l".into(),
            last_output: None,
            elapsed_seconds: 1,
        },
        ContentBlock::AgentNotice {
            id: "spawn_1".into(),
            agent: "explore".into(),
            focus: None,
            child_session_id: "child".into(),
            status: AgentNoticeStatus::Completed,
            output: "marker-agent_notice".into(),
            elapsed_seconds: 1,
        },
        ContentBlock::ResourceMention {
            server: "srv".into(),
            uri: "file:///r".into(),
            mime_type: None,
            content: "marker-resource_mention".into(),
            truncated: false,
        },
        ContentBlock::Reminder {
            source: "core".into(),
            kind: "test".into(),
            key: "core.test".into(),
            text: "marker-reminder".into(),
            attach: None,
            lifetime: NoteLifetime::Kept,
            on_compact: OnCompact::Drop,
            untrusted: false,
        },
        ContentBlock::OutputsCleared {
            tool_use_ids: vec!["marker-outputs_cleared".into()],
            cleared_at: 1,
            tokens_before: 0,
            tokens_after: 0,
        },
        ContentBlock::Image(ImageRef {
            hash: "0".repeat(64),
            media_type: "image/png".into(),
            bytes: 1,
            width: 1,
            height: 1,
            name: Some("marker-image".into()),
            original: None,
        }),
        ContentBlock::Unknown(serde_json::json!({"type": "hologram", "text": "marker-unknown"})),
    ];
    for block in &blocks {
        match block {
            ContentBlock::Text { .. }
            | ContentBlock::Thinking { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. }
            | ContentBlock::FileMention { .. }
            | ContentBlock::SkillInvocation { .. }
            | ContentBlock::MonitorNotice { .. }
            | ContentBlock::Compaction { .. }
            | ContentBlock::JobNotice { .. }
            | ContentBlock::AgentNotice { .. }
            | ContentBlock::ResourceMention { .. }
            | ContentBlock::Reminder { .. }
            | ContentBlock::OutputsCleared { .. }
            | ContentBlock::CommandNotice { .. }
            | ContentBlock::Image(_)
            | ContentBlock::Unknown(_) => {}
        }
    }
    blocks
}

/// Every role, with the same rule as [`every_block`].
pub fn every_role() -> Vec<rb_schema::transcript::Role> {
    use rb_schema::transcript::Role;
    let roles = vec![
        Role::System,
        Role::User,
        Role::Assistant,
        Role::Tool,
        Role::Note,
    ];
    for role in &roles {
        match role {
            Role::System | Role::User | Role::Assistant | Role::Tool | Role::Note => {}
        }
    }
    roles
}

/// The marker of each block in [`every_block`] that the model reads when it
/// rides on a message of `role`, by the rules every driver follows: the
/// user's own blocks on user messages, the model's text on its own, results
/// on tool messages, reminders on note messages. Reasoning and tool calls
/// are left out of the check: each driver sends them back in its own form.
pub fn visible_markers(role: rb_schema::transcript::Role) -> &'static [&'static str] {
    use rb_schema::transcript::Role;
    match role {
        Role::System => &[],
        Role::User => &[
            "marker-text",
            "marker-file_mention",
            "marker-skill_invocation",
            "marker-monitor_notice",
            "marker-job_notice",
            "marker-agent_notice",
            "marker-resource_mention",
            "marker-image",
        ],
        Role::Assistant => &["marker-text"],
        Role::Tool => &["marker-tool_result"],
        Role::Note => &["marker-reminder"],
    }
}
