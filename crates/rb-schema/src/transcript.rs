//! Transcript types: the messages a session holds and the blocks they carry.
//!
//! They are the session file format and travel inside `ServerEvent`, so every
//! side of the program names them: the daemon, the providers, the store and
//! the TUI. They depend on nothing else in the crate.

use crate::job::JobStatus;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Author of a transcript message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
    /// Text the harness, a plugin or a client put in front of the model
    /// between the user's words and its replies. A note message holds
    /// [`ContentBlock::Reminder`] blocks and nothing else.
    Note,
}

/// How long a note stays in front of the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteLifetime {
    /// It stays in the conversation like any other message.
    #[default]
    Kept,
    /// It is shown for one turn and cleared at the next user message, where
    /// the model supports that.
    Cleared,
}

impl NoteLifetime {
    pub fn is_kept(&self) -> bool {
        *self == Self::Kept
    }
}

/// What happens to a note when the conversation is compacted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnCompact {
    /// It is summarized with the rest of the history.
    #[default]
    Drop,
    /// Its text is appended again, unchanged, after the summary.
    Keep,
    /// Its producer is asked again after the summary and says it fresh.
    Reinject,
}

impl OnCompact {
    pub fn is_drop(&self) -> bool {
        *self == Self::Drop
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Terminal (or armed) state of a daemon-side periodic monitor (issue #94).
/// Shared by the runtime monitor, the persisted [`MonitorRecord`], and the
/// [`ContentBlock::MonitorNotice`] wake block, so all three agree on the
/// exact set of states. Serialized `snake_case` and round-trip stable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MonitorStatus {
    /// Registered and polling; no terminal condition reached yet.
    #[default]
    Armed,
    /// The success predicate matched.
    Succeeded,
    /// The failure predicate matched.
    Failed,
    /// The total deadline elapsed before any predicate matched.
    TimedOut,
    /// Cancelled by the model (`monitor_cancel`) or on session close.
    Cancelled,
    /// Too many consecutive check errors (spawn failures / per-check timeouts).
    Errored,
    /// The daemon restarted while this monitor was still armed; timers do not
    /// survive a restart, so it is retired with this status on session open.
    CancelledOnRestart,
}

impl MonitorStatus {
    /// True for states that end the monitor's life.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, MonitorStatus::Armed)
    }

    /// Lowercase label used in transcript notices and wake text.
    pub fn label(&self) -> &'static str {
        match self {
            MonitorStatus::Armed => "armed",
            MonitorStatus::Succeeded => "succeeded",
            MonitorStatus::Failed => "failed",
            MonitorStatus::TimedOut => "timed_out",
            MonitorStatus::Cancelled => "cancelled",
            MonitorStatus::Errored => "errored",
            MonitorStatus::CancelledOnRestart => "cancelled_on_restart",
        }
    }
}

/// How a background child agent ended, as its [`ContentBlock::AgentNotice`]
/// tells the parent. Serialized `snake_case`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentNoticeStatus {
    /// The child's turn ended by itself. `output` is its last reply.
    #[default]
    Completed,
    /// The child's run failed. `output` says why.
    Failed,
    /// The parent, the user or a closing session stopped the child.
    Cancelled,
}

impl AgentNoticeStatus {
    /// Lowercase label used in tool results and notices.
    pub fn label(&self) -> &'static str {
        match self {
            AgentNoticeStatus::Completed => "completed",
            AgentNoticeStatus::Failed => "failed",
            AgentNoticeStatus::Cancelled => "cancelled",
        }
    }
}

/// Opaque reasoning carried by a [`ContentBlock::Thinking`], in the form the
/// producing API wants it back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReasoningReplay {
    /// An Anthropic `redacted_thinking` block: reasoning the API encrypted
    /// in full. There is no readable text.
    AnthropicRedacted { data: String },
    /// An OpenAI Responses API `reasoning` output item. Requests are sent
    /// with `store: false`, so the item only resolves through its
    /// `encrypted_content`.
    OpenaiReasoning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// The `summary_text` parts, in order.
        #[serde(default)]
        summary: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
    },
}

/// What started a context compaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    /// The user asked for it with `/compact`.
    #[default]
    Manual,
    /// The context neared the model's window before a request.
    Auto,
    /// The provider rejected a request as too long for its context window.
    Overflow,
}

impl CompactionTrigger {
    /// Lowercase label for transcript notices.
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
            Self::Overflow => "overflow",
        }
    }
}

/// An image in a transcript. The bytes live in the session's blob store
/// under `hash`; the transcript keeps only this record, so a log of images
/// stays small and the same picture pasted twice is stored once.
///
/// `hash`, `media_type`, `bytes`, `width` and `height` describe what the
/// model is sent: the original, or its downscaled copy when ingest made one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    /// Lowercase hex SHA-256 of the stored bytes.
    pub hash: String,
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub media_type: String,
    /// Size of the stored bytes.
    pub bytes: u64,
    /// Pixel size.
    pub width: u32,
    pub height: u32,
    /// What the user and the model call it: `Image #1` for a paste, the
    /// path for a file. The chip in the UI and the line a compaction keeps
    /// for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The picture as it came, when ingest downscaled or re-encoded it. It
    /// is kept in the blob store and never sent to a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<ImageOriginal>,
}

/// The original of a downscaled [`ImageRef`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageOriginal {
    pub hash: String,
    pub media_type: String,
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
}

impl ImageRef {
    /// `name`, or `image` when it has none.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or("image")
    }

    /// One line that says what the image is, for a model that cannot see
    /// it, for a compaction summary and for the UI.
    pub fn describe(&self) -> String {
        format!(
            "{} ({}x{} {}, {})",
            self.label(),
            self.width,
            self.height,
            self.media_type.trim_start_matches("image/"),
            human_bytes(self.bytes)
        )
    }
}

/// `1536` as `1.5 KB`.
pub fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KB {
        format!("{bytes} B")
    } else if value < KB * KB {
        format!("{:.0} KB", value / KB)
    } else {
        format!("{:.1} MB", value / (KB * KB))
    }
}

/// Defines [`ContentBlock`] from its known variants, adds the `Unknown`
/// variant, and defines [`KnownType`] from the same list. A block type added
/// here is known to `unknown_block` and to the golden tests with no second
/// list to keep in step.
macro_rules! content_block {
    ($( $(#[$meta:meta])* $variant:ident $fields:tt, )*) => {
        /// A single block of content within a [`TranscriptMessage`].
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        pub enum ContentBlock {
            $( $(#[$meta])* $variant $fields, )*
            /// A block of a type this build does not know, written by a
            /// newer one. It keeps the JSON as it came, so a session or an
            /// event that carries one loads and writes back unchanged.
            /// Providers leave it out of requests and the TUI does not draw
            /// it.
            #[serde(untagged, deserialize_with = "unknown_block")]
            Unknown(serde_json::Value),
        }

        /// The `type` of every block this build knows, spelled as
        /// [`ContentBlock`] spells it.
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub(crate) enum KnownType {
            $( $(#[$meta])* $variant, )*
        }
    };
}

content_block! {
    Text {
        text: String,
    },
    /// Model reasoning. `text` is what a reader sees (empty when the API
    /// returned none). The other fields are opaque data a provider needs
    /// back, unchanged, when the conversation continues; each driver sends
    /// back only the reasoning its own API produced and drops the rest.
    Thinking {
        text: String,
        /// Anthropic's signature over a `thinking` block.
        #[serde(default)]
        signature: Option<String>,
        /// Reasoning that only makes sense to the API that produced it.
        /// Skipped from session JSON when absent so older transcripts
        /// round-trip unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<ReasoningReplay>,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
        /// Optional pre-computed, read-only preview of what running
        /// this tool with `input` would produce — e.g. the unified
        /// diff for `edit_file`. Only the transcript renderer reads
        /// it; providers strip it (they only forward `input` to the
        /// model). Skipped from session JSON when absent so older
        /// transcripts round-trip cleanly.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
    },
    ToolResult {
        tool_use_id: String,
        output: String,
        #[serde(default)]
        is_error: bool,
        /// Name of the tool that produced this result. Optional for
        /// backward compatibility with older session files that
        /// predate this field. Used by the transcript renderer to
        /// dispatch per-tool formatting (e.g. unified diffs for
        /// `edit_file`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        /// The tool's input arguments, carried through so the
        /// transcript renderer can produce per-tool compact summaries
        /// (e.g. the file path for `read_file`). Optional for backward
        /// compatibility with older session files.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<serde_json::Value>,
        /// What the tool handed the UI beside the text the model reads, such
        /// as the `{"diff": [...]}` of a file edit. Providers never send it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<serde_json::Value>,
        /// The hooks that changed this result, in the order they did, by
        /// their ids. Empty when the result is the tool's own.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modified_by: Vec<String>,
        /// When a compaction cleared this output (unix seconds). Set on the
        /// copy a request carries, from the `OutputsCleared` marker that
        /// names the call, and never on a stored result: the output stays as
        /// the tool wrote it. A driver sends a short placeholder in its
        /// place.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cleared_at: Option<u64>,
        /// Images the tool returned beside its text (`read_file` on a PNG,
        /// an MCP image result). A cleared result drops them with its text.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageRef>,
    },
    /// An `@file` mention attached to a user message. Carries the file
    /// content so providers can serialize it inline (the model sees the
    /// full text), while the TUI renders a compact card keyed off this
    /// block kind instead of parsing a blob.
    FileMention {
        /// Path the user mentioned (relative to the session cwd).
        path: String,
        /// File content (possibly truncated — see `truncated`).
        content: String,
        /// Number of lines in `content` (after any truncation).
        line_count: usize,
        /// Whether `content` was truncated to fit the byte cap.
        #[serde(default)]
        truncated: bool,
        /// Original file size in bytes before truncation.
        #[serde(default)]
        original_bytes: u64,
    },
    /// A user-invoked skill (`/fun-fact cats`). The TUI renders the compact
    /// invocation (`/name args`), while providers serialize `prompt` (the
    /// expanded SKILL.md body with `$ARGUMENTS` and positional `$1`..`$N`
    /// substituted) as the user's text — so the model sees the full
    /// instruction. Persists in the session so the conversation keeps the
    /// skill turn at that point.
    SkillInvocation {
        /// Skill name (the `/name` the user typed).
        name: String,
        /// Raw argument string after the name (may be empty).
        #[serde(default)]
        args: String,
        /// Expanded skill body sent to the model.
        prompt: String,
    },
    /// A daemon-side monitor reached a terminal state and woke the session
    /// (issue #94). Rides on a `Role::User` continuation message; providers
    /// serialize it to inline text (the model sees the outcome), while the TUI
    /// renders it from this typed block instead of parsing a blob.
    MonitorNotice {
        /// Monitor id (the value `monitor_register` returned).
        id: String,
        /// The shell command the monitor was polling.
        command: String,
        /// Terminal state that triggered the wake.
        status: MonitorStatus,
        /// The last check's combined stdout/stderr, when available.
        #[serde(default)]
        last_output: Option<String>,
        /// Number of checks run before the terminal state.
        #[serde(default)]
        checks: u32,
        /// Wall-clock seconds from arming to the terminal state.
        #[serde(default)]
        elapsed_seconds: u64,
    },
    /// A compaction boundary. Rides on a display-only `Role::System` message
    /// appended when the conversation was compacted, so providers never see
    /// the block itself. The provider-facing history is rebuilt from the
    /// latest one: `summary` stands in for every message before
    /// `first_kept_id`, and the messages from there on go verbatim.
    Compaction {
        summary: String,
        trigger: CompactionTrigger,
        /// Id of the oldest message kept verbatim. `None` when nothing was
        /// kept: only messages after this boundary follow the summary.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_kept_id: Option<String>,
        /// Estimated context tokens before and after the compaction.
        #[serde(default)]
        tokens_before: u32,
        #[serde(default)]
        tokens_after: u32,
        /// How many messages the summary replaced.
        #[serde(default)]
        summarized_messages: usize,
        /// Files read and changed in the summarized part, carried from
        /// earlier boundaries too, so the next model knows where to look.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files_read: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files_modified: Vec<String>,
        /// The model that wrote the summary.
        #[serde(default)]
        model: String,
        /// What `compact.before` hooks asked to keep with this boundary,
        /// by key. The harness never reads it: `compact.after` hooks get
        /// it back and a plugin finds it again in the transcript.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        preserve: BTreeMap<String, serde_json::Value>,
    },
    /// A background shell job ended and woke the session. Rides on a
    /// `Role::User` message like [`ContentBlock::MonitorNotice`]: providers
    /// serialize it to inline text, the TUI renders it from the typed block.
    JobNotice {
        /// Job id (the value the `shell` call returned).
        id: String,
        command: String,
        /// How the job ended. Never `Running`.
        status: JobStatus,
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        signal: Option<i32>,
        /// Where the full output is.
        log_path: String,
        /// The last lines of output, when there was any.
        #[serde(default)]
        last_output: Option<String>,
        /// Wall-clock seconds the job ran.
        #[serde(default)]
        elapsed_seconds: u64,
    },
    /// A child agent started in the background ended and woke its parent.
    /// Rides on a `Role::User` message like [`ContentBlock::JobNotice`]:
    /// providers serialize it to inline text, the TUI renders it from the
    /// typed block.
    AgentNotice {
        /// The id the background spawn returned.
        id: String,
        /// The agent definition the child ran as.
        agent: String,
        /// Short display focus, absent in older transcripts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
        /// The child's own session, which holds its whole transcript.
        child_session_id: String,
        status: AgentNoticeStatus,
        /// The child's last reply, or why it failed. Cut to a bounded size.
        #[serde(default)]
        output: String,
        /// Wall-clock seconds the child ran.
        #[serde(default)]
        elapsed_seconds: u64,
    },
    /// An `@server:uri` mention of an MCP server's resource, read by the
    /// daemon when the message was sent. Rides on a user message like
    /// [`ContentBlock::FileMention`]: providers serialize it inline, the TUI
    /// renders a card.
    ResourceMention {
        server: String,
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        /// The text, or for binary content a line naming the file it was
        /// saved to. Possibly cut: see `truncated`.
        content: String,
        #[serde(default)]
        truncated: bool,
    },
    /// One note in a `Role::Note` message, and only there. Every text that
    /// reaches the model between the system prompt and the user's own words
    /// is stored as one of these, so a transcript shows all of it.
    Reminder {
        /// Who produced it: `core`, `plugin:<name>`, `client:<name>`,
        /// `host`, `user` or `project`. Set by the harness, never by the
        /// producer.
        source: String,
        /// What it is about, for the reader and the UI: `[a-z0-9_.-]{1,64}`.
        kind: String,
        /// `<producer>.<name>`: the same key twice is the same note said
        /// again.
        key: String,
        text: String,
        /// The tool call this note concerns, from the batch it followed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attach: Option<String>,
        /// How long it was shown, as it was delivered.
        #[serde(default, skip_serializing_if = "NoteLifetime::is_kept")]
        lifetime: NoteLifetime,
        /// What a compaction does with it.
        #[serde(default, skip_serializing_if = "OnCompact::is_drop")]
        on_compact: OnCompact,
        /// The text came from somewhere the harness does not trust, such as
        /// a subagent or a client that is not the session's owner.
        #[serde(default, skip_serializing_if = "is_false")]
        untrusted: bool,
    },
    /// Old tool outputs a compaction cleared instead of summarizing. Rides
    /// on a display-only `Role::System` message appended behind the results
    /// it names, so providers never see the block itself. The results stay
    /// in the transcript as the tools wrote them. From the marker on, a
    /// request carries each named result with `cleared_at` set, and the
    /// drivers send a placeholder for its output. The session log only
    /// appends, so the marker is a message of its own and not a field
    /// written into the result.
    OutputsCleared {
        /// The calls whose results were cleared.
        tool_use_ids: Vec<String>,
        /// Unix seconds.
        cleared_at: u64,
        /// Estimated context tokens before and after.
        #[serde(default)]
        tokens_before: u32,
        #[serde(default)]
        tokens_after: u32,
    },
    /// The answer of a slash command, for a reader and not for the model.
    /// Rides on a display-only `Role::System` message a client appends, so
    /// providers never see it. A Lua renderer draws it: an echo of the
    /// command, then the title, the lines, the table and the sections.
    CommandNotice {
        /// What the user ran, such as `/theme nord`. The echo line.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// How it went. Absent for a plain answer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<CommandStatus>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lines: Vec<String>,
        /// Two aligned columns: a name and what it is.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        table: Vec<CommandRow>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sections: Vec<CommandSection>,
    },
    /// An image the user attached to a message (a paste, an `@path.png`
    /// mention, `--image`). Providers send it as a vision block, or as a
    /// one-line placeholder when the model cannot take images. The TUI draws
    /// a chip.
    Image(ImageRef),
}

/// How a command went, for the glyph and color of its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    Ok,
    Info,
    Warn,
    Err,
}

/// A row of a command answer's table: a name and its description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRow {
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub desc: String,
    /// The row is the one in use, such as the active theme.
    #[serde(default, skip_serializing_if = "is_false")]
    pub current: bool,
}

/// A headed part of a command answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSection {
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub table: Vec<CommandRow>,
}

/// Accept a block whose `type` this build does not know. One that names a
/// known type but does not parse as it is an error, as it was before
/// unknown blocks were kept.
fn unknown_block<'de, D>(deserializer: D) -> Result<serde_json::Value, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    let value = serde_json::Value::deserialize(deserializer)?;
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some(kind) if serde_json::from_value::<KnownType>(kind.into()).is_ok() => {
            Err(D::Error::custom(format!("invalid `{kind}` content block")))
        }
        Some(_) => Ok(value),
        None => Err(D::Error::custom("a content block has no `type`")),
    }
}

/// A single message in the conversation transcript.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptMessage {
    pub id: String,
    pub role: Role,
    pub content: Vec<ContentBlock>,
    pub created_at: u64,
}

/// Assemble the content blocks for a submitted user message: every file
/// mention first (preserving the order they were given), then the raw typed
/// text as a trailing `Text` block. An empty `mentions` list yields a single
/// `Text` block — identical to the pre-mention behavior.
pub fn assemble_user_blocks(
    text: impl Into<String>,
    mentions: Vec<ContentBlock>,
) -> Vec<ContentBlock> {
    let mut blocks = mentions;
    blocks.push(ContentBlock::Text { text: text.into() });
    blocks
}

/// What the user submits: the typed text and the file mentions that go with
/// it. The input of an in-process agent's run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UserInput {
    pub text: String,
    pub mentions: Vec<ContentBlock>,
}

impl UserInput {
    /// Input of `text` alone, with no mentions.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            mentions: Vec::new(),
        }
    }

    /// The content blocks of the user message, as [`assemble_user_blocks`]
    /// orders them.
    pub fn into_blocks(self) -> Vec<ContentBlock> {
        assemble_user_blocks(self.text, self.mentions)
    }
}

impl TranscriptMessage {
    pub fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            role,
            content,
            created_at: now_unix(),
        }
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![ContentBlock::Text { text: text.into() }])
    }

    /// A user turn that invoked a skill: rendered compactly as `/name args`,
    /// but carrying the expanded `prompt` for the model.
    pub fn skill_invocation(
        name: impl Into<String>,
        args: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self::new(
            Role::User,
            vec![ContentBlock::SkillInvocation {
                name: name.into(),
                args: args.into(),
                prompt: prompt.into(),
            }],
        )
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self::new(
            Role::Assistant,
            vec![ContentBlock::Text { text: text.into() }],
        )
    }

    pub fn system_text(text: impl Into<String>) -> Self {
        Self::new(Role::System, vec![ContentBlock::Text { text: text.into() }])
    }
}

pub fn now_unix() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Constructors set the right role and content ---

    #[test]
    fn user_text_sets_role_and_content() {
        let msg = TranscriptMessage::user_text("hello");
        assert_eq!(msg.role, Role::User);
        assert_eq!(msg.content.len(), 1);
        if let ContentBlock::Text { text } = &msg.content[0] {
            assert_eq!(text, "hello");
        } else {
            panic!("expected Text content block");
        }
    }

    #[test]
    fn assistant_text_sets_role_and_content() {
        let msg = TranscriptMessage::assistant_text("response");
        assert_eq!(msg.role, Role::Assistant);
        assert_eq!(msg.content.len(), 1);
        if let ContentBlock::Text { text } = &msg.content[0] {
            assert_eq!(text, "response");
        } else {
            panic!("expected Text content block");
        }
    }

    #[test]
    fn system_text_sets_role_and_content() {
        let msg = TranscriptMessage::system_text("sys");
        assert_eq!(msg.role, Role::System);
        assert_eq!(msg.content.len(), 1);
        if let ContentBlock::Text { text } = &msg.content[0] {
            assert_eq!(text, "sys");
        } else {
            panic!("expected Text content block");
        }
    }

    // --- TranscriptMessage::new with mixed content ---

    #[test]
    fn new_with_empty_content_list() {
        let msg = TranscriptMessage::new(Role::User, vec![]);
        assert_eq!(msg.role, Role::User);
        assert!(msg.content.is_empty());
        assert!(!msg.id.is_empty(), "id must be set even for empty content");
    }

    // --- Serde round-trip ---

    #[test]
    fn round_trip_thinking_block() {
        let msg = TranscriptMessage::new(
            Role::Assistant,
            vec![ContentBlock::Thinking {
                text: "thinking...".to_string(),
                signature: Some("sig-abc".to_string()),
                replay: None,
            }],
        );
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            !json.contains("replay"),
            "an absent replay stays out of session JSON: {json}"
        );
        let rt: TranscriptMessage = serde_json::from_str(&json).unwrap();
        if let ContentBlock::Thinking {
            text, signature, ..
        } = &rt.content[0]
        {
            assert_eq!(text, "thinking...");
            assert_eq!(signature.as_deref(), Some("sig-abc"));
        } else {
            panic!("expected Thinking block after round-trip");
        }
    }

    /// Opaque reasoning survives a save and load unchanged, so it can be
    /// sent back to the API that produced it.
    #[test]
    fn round_trip_thinking_replay() {
        let blocks = vec![
            ContentBlock::Thinking {
                text: String::new(),
                signature: None,
                replay: Some(ReasoningReplay::AnthropicRedacted {
                    data: "EmwKAhgBEgy3va3pzix/LafPsn4a".to_string(),
                }),
            },
            ContentBlock::Thinking {
                text: "Checked the parser.\n\nNow the tests.".to_string(),
                signature: None,
                replay: Some(ReasoningReplay::OpenaiReasoning {
                    id: Some("rs_1".to_string()),
                    summary: vec![
                        "Checked the parser.".to_string(),
                        "Now the tests.".to_string(),
                    ],
                    encrypted_content: Some("gAAAAAB".to_string()),
                }),
            },
        ];
        let msg = TranscriptMessage::new(Role::Assistant, blocks);
        let json = serde_json::to_string(&msg).unwrap();
        let rt: TranscriptMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(serde_json::to_string(&rt).unwrap(), json);
    }

    /// Session files written before `replay` existed still load.
    #[test]
    fn thinking_without_replay_field_loads() {
        let block: ContentBlock =
            serde_json::from_str(r#"{"type":"thinking","text":"t","signature":"s"}"#).unwrap();
        assert!(matches!(
            block,
            ContentBlock::Thinking {
                replay: None,
                signature: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn legacy_block_json_without_file_mention_still_deserializes() {
        // A stored session predating FileMention must still load.
        let json = r#"[
            {"type":"text","text":"hi"},
            {"type":"tool_use","id":"t","name":"n","input":{}},
            {"type":"tool_result","tool_use_id":"t","output":"o"}
        ]"#;
        let blocks: Vec<ContentBlock> = serde_json::from_str(json).unwrap();
        assert_eq!(blocks.len(), 3);
    }

    #[test]
    fn assemble_user_blocks_empty_mentions_is_single_text() {
        let blocks = assemble_user_blocks("just text", vec![]);
        assert_eq!(blocks.len(), 1);
        assert!(matches!(&blocks[0], ContentBlock::Text { text } if text == "just text"));
    }

    #[test]
    fn assemble_user_blocks_mentions_first_then_text() {
        let mentions = vec![
            ContentBlock::FileMention {
                path: "a.rs".to_string(),
                content: "a".to_string(),
                line_count: 1,
                truncated: false,
                original_bytes: 1,
            },
            ContentBlock::FileMention {
                path: "b.rs".to_string(),
                content: "b".to_string(),
                line_count: 1,
                truncated: false,
                original_bytes: 1,
            },
        ];
        let blocks = assemble_user_blocks("review these", mentions.clone());
        assert_eq!(
            UserInput {
                text: "review these".to_string(),
                mentions,
            }
            .into_blocks(),
            blocks
        );
        assert_eq!(
            UserInput::text("just text").into_blocks(),
            assemble_user_blocks("just text", vec![])
        );
        assert_eq!(blocks.len(), 3);
        assert!(matches!(&blocks[0], ContentBlock::FileMention { path, .. } if path == "a.rs"));
        assert!(matches!(&blocks[1], ContentBlock::FileMention { path, .. } if path == "b.rs"));
        assert!(matches!(&blocks[2], ContentBlock::Text { text } if text == "review these"));
    }

    #[test]
    fn job_notice_block_round_trips_and_older_json_still_parses() {
        let block = ContentBlock::JobNotice {
            id: "job_1".into(),
            command: "make".into(),
            status: JobStatus::Exited,
            exit_code: Some(2),
            signal: None,
            log_path: "/x/job_1.log".into(),
            last_output: Some("boom".into()),
            elapsed_seconds: 9,
        };
        let json = serde_json::to_string(&block).expect("serialize");
        assert!(json.contains("\"type\":\"job_notice\""), "{json}");
        let back: ContentBlock = serde_json::from_str(&json).expect("deserialize");
        assert!(matches!(
            back,
            ContentBlock::JobNotice {
                exit_code: Some(2),
                ..
            }
        ));
        // Only the required fields: the optional ones default.
        let minimal =
            r#"{"type":"job_notice","id":"j","command":"c","status":"killed","log_path":"/l"}"#;
        let parsed: ContentBlock = serde_json::from_str(minimal).expect("minimal");
        assert!(matches!(
            parsed,
            ContentBlock::JobNotice {
                status: JobStatus::Killed,
                exit_code: None,
                ..
            }
        ));
    }
}
