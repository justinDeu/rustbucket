//! The stream protocol 2 carries to clients (`SessionEvent`, `Event`), and
//! `EventMapper`, which builds it from the `ServerEvent`s a session sends.
//!
//! [`FailureKind`] lives in `rb_schema::event` beside `TurnEvent`, since the
//! turn loop names it too. It is re-exported here, where the `result` and
//! `error` events carry it.

pub use rb_schema::event::FailureKind;

use crate::{CodeRestore, ServerEvent};
use rb_schema::approval::{BatchApprovalItem, HeldToolInfo};
use rb_schema::hook::PatchChange;
use rb_schema::model::ReasoningEffort;
use rb_schema::session::SpawnSurface;
use rb_schema::status::StatusSnapshot;
use rb_schema::transcript::{
    CompactionTrigger, ContentBlock, NoteLifetime, Role, TranscriptMessage,
};
use rb_schema::usage::{SubscriptionUsage, Usage};
use serde::{Deserialize, Serialize};

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One event of a session's stream: the event and where it belongs. This is
/// the event whole, as `rustbucket run --output-format stream-json` prints it and as
/// clients read it.
///
/// The socket carries it shorter (see [`wire`]): the session, its parent
/// call and the version go once per attach in a [`StreamHeader`], and a
/// `turn_id` the previous event of the stream had already is left out.
/// [`Resolver`] puts them back.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionEvent {
    /// [`crate::EVENT_VERSION`].
    pub v: u32,
    /// Rises by at least one with every event of the session, across turns
    /// and daemon restarts. A client that kept the last one it saw resumes
    /// the stream after it.
    pub seq: u64,
    /// When the daemon sent it, in milliseconds since the Unix epoch. Absent
    /// on the deltas ([`Event::is_delta`]): they come by the thousand, and
    /// the events around them carry the time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<u64>,
    pub session_id: String,
    /// The turn the event belongs to. Absent outside a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// The tool call of a parent agent the event's agent runs under: set on
    /// every event of a child agent's session, which streams on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    #[serde(flatten)]
    pub event: Event,
    /// How the socket carries the event. Not part of the event's line.
    #[serde(skip)]
    pub wire: Wire,
}

/// What the socket form of a [`SessionEvent`] needs beyond the event: set by
/// the bus that numbers it, read back by the client that resolves it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wire {
    /// The stream the event belongs to, as its [`StreamHeader`] named it.
    pub sid: u32,
    /// The event's `turn_id` is the one of the event before it in the
    /// stream, so the socket leaves it out.
    pub same_turn: bool,
}

/// What every event of one session's stream on a connection shares, sent
/// once when the connection attaches, before any of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamHeader {
    /// The short name the stream's events go by on this connection. The
    /// daemon gives each session's stream its own while it runs.
    pub sid: u32,
    /// [`crate::EVENT_VERSION`].
    pub v: u32,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    /// The turn of the event before the first one that follows: what the
    /// first event means when it leaves its `turn_id` out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

/// Puts back what the socket left out of each event, from the headers of the
/// streams a connection attached to. One per connection.
#[derive(Debug, Default)]
pub struct Resolver {
    streams: std::collections::HashMap<u32, StreamHeader>,
}

impl Resolver {
    /// Take a stream's header. A second header for the same stream (the
    /// connection attached again) starts it over.
    pub fn header(&mut self, header: StreamHeader) {
        self.streams.insert(header.sid, header);
    }

    /// Fill in `event`, read from the socket, from its stream's header and
    /// the events before it. `false` for an event of a stream that sent no
    /// header, which a client cannot place and skips.
    pub fn resolve(&mut self, event: &mut SessionEvent) -> bool {
        let Some(stream) = self.streams.get_mut(&event.wire.sid) else {
            return false;
        };
        if event.wire.same_turn {
            event.turn_id.clone_from(&stream.turn_id);
        } else {
            stream.turn_id.clone_from(&event.turn_id);
        }
        event.v = stream.v;
        event.session_id.clone_from(&stream.session_id);
        event
            .parent_tool_use_id
            .clone_from(&stream.parent_tool_use_id);
        true
    }

    /// A message read from the socket, as its reader hands it on: a header
    /// is taken and gives nothing, an event comes back whole (nothing for one
    /// of a stream with no header), anything else as it is.
    pub fn read(&mut self, message: crate::ServerMessage) -> Option<crate::ServerMessage> {
        match message {
            crate::ServerMessage::Stream(header) => {
                self.header(header);
                None
            }
            crate::ServerMessage::Event(mut event) => self
                .resolve(&mut event)
                .then_some(crate::ServerMessage::Event(event)),
            other => Some(other),
        }
    }
}

/// The socket form of a stream event, inside a
/// [`crate::ServerMessage::Event`]:
///
/// ```json
/// {"kind":"event","seq":4294967304,"sid":3,"type":"text_delta","text":"token "}
/// ```
///
/// `sid` stands for the session (see [`StreamHeader`]). `turn_id` is left out
/// when it is the previous event's, and is `null` when the event belongs to
/// no turn and the previous one did. `ts` is as in [`SessionEvent`].
pub mod wire {
    use super::{Event, SessionEvent, Wire};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize)]
    struct Out<'a> {
        seq: u64,
        sid: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        ts: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_id: Option<Option<&'a str>>,
        #[serde(flatten)]
        event: &'a Event,
    }

    #[derive(Deserialize)]
    struct In {
        seq: u64,
        sid: u32,
        #[serde(default)]
        ts: Option<u64>,
        /// Absent, `null` or the id: three meanings, so not a plain option.
        #[serde(default, deserialize_with = "present")]
        turn_id: Option<Option<String>>,
        #[serde(flatten)]
        event: Event,
    }

    /// A field that is present, `null` or not.
    fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
        Option::<String>::deserialize(d).map(Some)
    }

    pub fn serialize<S: Serializer>(event: &SessionEvent, s: S) -> Result<S::Ok, S::Error> {
        Out {
            seq: event.seq,
            sid: event.wire.sid,
            ts: event.ts,
            turn_id: (!event.wire.same_turn).then_some(event.turn_id.as_deref()),
            event: &event.event,
        }
        .serialize(s)
    }

    /// The event as the socket had it: `v`, the session and the parent call
    /// are empty, and a left-out `turn_id` is `None` until a
    /// [`super::Resolver`] fills them in.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SessionEvent, D::Error> {
        let event = In::deserialize(d)?;
        Ok(SessionEvent {
            v: 0,
            seq: event.seq,
            ts: event.ts,
            session_id: String::new(),
            turn_id: event.turn_id.clone().flatten(),
            parent_tool_use_id: None,
            event: event.event,
            wire: Wire {
                sid: event.sid,
                same_turn: event.turn_id.is_none(),
            },
        })
    }
}

/// What happened in a session. The variants are the ones a producer exists
/// for. A client skips a type it does not know.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Event {
    /// The user's message, or the notices a wake delivers in its place.
    UserMessage {
        message: TranscriptMessage,
    },
    /// A line the daemon added to the transcript: a cancel marker, a
    /// monitor's outcome. Some are kept with the session, some
    /// are shown only.
    SystemMessage {
        message: TranscriptMessage,
    },
    AssistantStart,
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    ToolUseStart {
        id: String,
        name: String,
    },
    ToolUseDelta {
        id: String,
        partial_json: String,
    },
    ToolUseStop {
        id: String,
    },
    /// The assistant's message, complete.
    AssistantMessage {
        message: TranscriptMessage,
    },
    /// The result of a tool call, carried once: the message holds the
    /// output, the tool's name and its input.
    ToolResult {
        message: TranscriptMessage,
        #[serde(default, skip_serializing_if = "ToolOutcome::is_ran")]
        outcome: ToolOutcome,
    },
    /// A slice of a running tool call's output, for display only. Anything
    /// the daemon dropped while coalescing is counted in `skipped_bytes`.
    ToolProgress {
        tool_use_id: String,
        chunk: String,
        #[serde(default, skip_serializing_if = "is_zero")]
        skipped_bytes: u64,
    },
    /// The turn paused: these calls wait for the user's decision. `held`
    /// are the calls of the same batch the policy allowed, which run with
    /// the approved ones.
    ApprovalRequested {
        requests: Vec<BatchApprovalItem>,
        held: Vec<HeldToolInfo>,
    },
    ApprovalResolved {
        approval_ids: Vec<String>,
    },
    /// A child agent of this session started or finished.
    Subagent {
        phase: SubagentPhase,
        child_session_id: String,
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_use_id: Option<String>,
        #[serde(default)]
        surface: SpawnSurface,
        /// Whether the finished run failed. Absent when it started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<rb_schema::transcript::AgentNoticeStatus>,
    },
    Usage {
        turn: Usage,
        session_total: Usage,
        /// The context the session holds, estimated after the response.
        context_tokens: u64,
        /// What the session has cost in US dollars. `None` when a response
        /// could not be priced.
        #[serde(default)]
        session_cost: Option<f64>,
        /// Where the tokens of the request this response answers went.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        breakdown: Option<rb_schema::status::ContextBreakdown>,
        /// The ledger row the response added to the session's spend.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spend: Option<rb_schema::usage::ResponseSpend>,
    },
    /// Account-level subscription usage for the session's provider.
    RateLimit {
        usage: SubscriptionUsage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    Compaction {
        phase: CompactionPhase,
        trigger: CompactionTrigger,
        /// The boundary message appended to the transcript. Set when it
        /// finished.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<TranscriptMessage>,
        /// The context estimate after it. Set when it finished.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<u32>,
        /// Why it failed. Set when it failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    State {
        state: SessionState,
    },
    /// A status line the daemon sent: nothing the transcript keeps.
    Notice {
        text: String,
    },
    /// A request failed for a transient reason before any content arrived,
    /// and is sent again at `retry_at`, in milliseconds since the Unix
    /// epoch. Nothing is recorded: the request's next event supersedes it.
    Retry {
        /// Which retry this is, counting from 1.
        attempt: u32,
        max_retries: u32,
        cause: rb_schema::event::RetryCause,
        /// The HTTP status of the failed attempt, when it had one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        reason: String,
        delay_ms: u64,
        retry_at: u64,
    },
    Error {
        code: String,
        message: String,
        #[serde(default)]
        retryable: bool,
    },
    /// How a turn ended: sent once per turn, right before the session goes
    /// idle. A turn that pauses for approval is not over, so it has none
    /// until the calls are answered and the turn ends.
    Result(TurnResult),
    /// The transcript was cut back to just before a user turn. Every other
    /// event adds to the transcript, so a client that has this one replaces
    /// what it holds with `messages` and the settings here, and a client that
    /// resumes the stream from a `seq` before it gets it, in order.
    Rewound {
        revision: u64,
        /// How many messages left the transcript.
        removed_messages: usize,
        /// The newest messages of what is left, with `earlier` before them.
        messages: Vec<TranscriptMessage>,
        #[serde(default)]
        earlier: usize,
        permission_mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode_stamp: Option<crate::ModeStamp>,
        usage_total: Usage,
        last_context_tokens: u32,
        #[serde(default)]
        session_cost: Option<f64>,
        provider: String,
        model: String,
        #[serde(default)]
        reasoning_effort: Option<ReasoningEffort>,
        #[serde(default)]
        context_window: Option<u32>,
        /// The workspace files a rewind restored, when it restored any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<CodeRestore>,
        /// A line for the transcript when a setting could not be restored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
    },
    /// A note message: what the harness, a plugin or a client put in front
    /// of the model. `MessageInjected` follows for each of its notes.
    NoteMessage {
        message: TranscriptMessage,
    },
    /// One note of the note message just sent.
    MessageInjected {
        message_index: usize,
        key: String,
        source: String,
        /// The note's `kind`, under another name: `kind` is the tag of the
        /// protocol 2 message that carries an event.
        note_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attach: Option<String>,
        lifetime: NoteLifetime,
        bytes: usize,
    },
    /// A hook changed a tool call or its result.
    HookPatched {
        tool_use_id: String,
        event: String,
        owner: String,
        change: PatchChange,
    },
    /// The session's status changed. Each snapshot is complete, so a client
    /// that resumes the stream needs only the last one it gets.
    Status {
        status: StatusSnapshot,
    },
    /// A client attached to the session: what it runs on. Sent when a
    /// session opens, after the client is attached and before any provider
    /// call, so a stream that starts with it knows the session it follows.
    Init(SessionInit),
}

impl Event {
    /// The events that stream a part of something, many to one message or
    /// call: they carry no `ts`, and a connection behind on its writes may
    /// join a run of them into one.
    pub fn is_delta(&self) -> bool {
        matches!(
            self,
            Self::TextDelta { .. }
                | Self::ThinkingDelta { .. }
                | Self::ToolUseDelta { .. }
                | Self::ToolProgress { .. }
        )
    }
}

/// What a session runs on, as [`Event::Init`] reports it. The session's id
/// is the envelope's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionInit {
    pub cwd: String,
    pub provider: String,
    pub model: String,
    /// The daemon's build.
    pub version: String,
    pub permission_mode: String,
    /// The tools the model can call when the session opens. Servers that
    /// connect later add theirs.
    pub tools: Vec<String>,
    /// The plugins loaded for the session. The runtime is no plugin and is
    /// not listed.
    pub plugins: Vec<String>,
    /// The configuration files that were read, global first.
    pub config_layers: Vec<String>,
    /// The session continues a saved one.
    #[serde(default)]
    pub resumed: bool,
    /// Project files that would have run or changed the prompt and were
    /// skipped because the user has not trusted the workspace. Pass
    /// `--trust` to load them for the run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_project_code: Vec<String>,
    /// The system prompt's bands and sections, with owners and hashes, and
    /// what changed against the last session of the same config. Present
    /// once the prompt is assembled: a headless run's is, a new interactive
    /// session's is not until its first request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<rb_schema::prompt::PromptInit>,
}

/// A tool call the permission policy refused.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Denial {
    pub tool: String,
    pub args: serde_json::Value,
    pub reason: String,
}

/// How one turn ended. The field names follow the `result` line of Claude
/// Code's `stream-json`, where a name means the same.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnResult {
    pub subtype: ResultSubtype,
    /// Why the turn failed. Set with `subtype` `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<FailureKind>,
    /// True for every subtype but `success`.
    pub is_error: bool,
    /// What went wrong, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The text of the turn's last assistant message. Empty when it had none.
    pub result: String,
    /// Parsed by a headless client only after validating its own turn against
    /// `--output-schema`. Ordinary session events omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<serde_json::Value>,
    /// Model answers in the turn. A tool round trip adds one.
    pub num_turns: u32,
    /// What the turn's answers used, summed.
    pub usage: Usage,
    /// What the whole session has used, this turn included.
    pub session_usage: Usage,
    /// What the whole session has cost in US dollars, this turn included.
    /// Absent when a response could not be priced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cost_usd: Option<f64>,
    /// The limit the turn reached, with `max_turns`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    /// The calls the policy refused during the turn, in order.
    pub permission_denials: Vec<Denial>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// What to pass to `rustbucket run --resume` to go on from here. A native
    /// session's is its id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// From the turn's first event to its end. A pause for approval counts.
    pub duration_ms: u64,
}

impl TurnResult {
    /// A turn that failed before a session could answer: no text, no usage.
    pub fn failed(kind: FailureKind, error: impl Into<String>) -> Self {
        Self {
            subtype: ResultSubtype::Error,
            failure_kind: Some(kind),
            is_error: true,
            error: Some(error.into()),
            result: String::new(),
            structured_output: None,
            num_turns: 0,
            usage: Usage::default(),
            session_usage: Usage::default(),
            session_cost_usd: None,
            max_turns: None,
            permission_denials: Vec::new(),
            provider: None,
            model: None,
            resume: None,
            duration_ms: 0,
        }
    }

    /// A run that ended well with no model answer behind it: a command that
    /// started no turn. `text` is what the command said.
    pub fn succeeded(text: impl Into<String>) -> Self {
        Self {
            subtype: ResultSubtype::Success,
            failure_kind: None,
            is_error: false,
            error: None,
            result: text.into(),
            ..Self::failed(FailureKind::Internal, "")
        }
    }

    /// Mark the turn as cancelled, with `error` saying by what.
    pub fn cancelled(mut self, error: impl Into<String>) -> Self {
        self.subtype = ResultSubtype::Cancelled;
        self.failure_kind = None;
        self.is_error = true;
        self.error = Some(error.into());
        self
    }

    /// Mark the turn as failed for `kind`, with `error` saying how.
    pub fn failed_with(mut self, kind: FailureKind, error: impl Into<String>) -> Self {
        self.subtype = ResultSubtype::Error;
        self.failure_kind = Some(kind);
        self.is_error = true;
        self.error = Some(error.into());
        self
    }
}

/// How a [`Event::ToolResult`] came about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    /// The call was judged and its result reported: it ran, failed, or was
    /// cancelled with the batch it was part of.
    #[default]
    Ran,
    /// The permission policy refused it before it ran. The output is the
    /// reason the model reads.
    Denied,
    /// The call never got a result of its own: the turn was cancelled or
    /// the daemon restarted while it was open, and the loop answered it.
    Interrupted,
}

impl ToolOutcome {
    fn is_ran(&self) -> bool {
        *self == Self::Ran
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentPhase {
    Spawned,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPhase {
    Started,
    Finished,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// No turn runs: the session takes the next message.
    Idle,
    /// The session closed.
    Closed,
    /// Someone asked the turn to stop and it is winding down: running tools
    /// are being stopped and every open call answered. `Idle` follows.
    Cancelling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultSubtype {
    /// The model finished its turn.
    Success,
    /// The turn failed or reached a limit. `failure_kind` says which.
    Error,
    /// Someone cancelled the turn, or the user denied the calls it waited on.
    Cancelled,
}

/// Where a host event goes in protocol 2.
#[derive(Debug)]
pub enum Mapped {
    /// Into the session's stream.
    Event(Event),
    /// To the clients as it is, outside the stream.
    Push(ServerEvent),
    /// Nowhere: the stream carries it inside another event.
    Folded,
}

/// A tool call's result as the executor reports it beside the message.
#[derive(Debug, PartialEq)]
struct Report {
    tool: String,
    args: serde_json::Value,
    output: String,
    is_error: bool,
}

/// Turns the events a host sends to a session's clients into the stream
/// protocol 2 carries. One per session: a tool result is two or three host
/// events (a denial, the report, the message), and the stream carries it
/// once, so the mapper keeps the first ones until the message comes. The
/// executor sends them back to back.
#[derive(Debug, Default)]
pub struct EventMapper {
    report: Option<Report>,
    denial: Option<Report>,
    turn: TurnSummary,
}

/// What the mapper has seen of the turn in progress, for its
/// [`TurnResult`].
#[derive(Debug, Default)]
struct TurnSummary {
    /// When the turn's first event came.
    started: Option<std::time::Instant>,
    text: String,
    answers: u32,
    usage: Usage,
    session_usage: Usage,
    session_cost: Option<f64>,
    denials: Vec<Denial>,
    /// The first error of the turn: its tag and message.
    error: Option<(String, String)>,
    cancelled: bool,
    max_turns: Option<u32>,
}

/// What the mapper does not see in the events and a host knows when a turn
/// ends.
#[derive(Debug)]
pub struct TurnFacts<'a> {
    pub session_id: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
}

impl EventMapper {
    /// Map `event`, sent to the clients of `session_id`.
    pub fn map(&mut self, session_id: &str, event: ServerEvent) -> Mapped {
        let own = |id: &str| id == session_id;
        let event = match event {
            ServerEvent::ToolExecuted { tool, args, result } => {
                self.report = Some(Report {
                    tool,
                    args,
                    output: result,
                    is_error: false,
                });
                return Mapped::Folded;
            }
            ServerEvent::ToolError { tool, args, error } => {
                self.report = Some(Report {
                    tool,
                    args,
                    output: error,
                    is_error: true,
                });
                return Mapped::Folded;
            }
            ServerEvent::ToolDenied { tool, args, reason } => {
                self.denial = Some(Report {
                    tool,
                    args,
                    output: reason,
                    is_error: true,
                });
                return Mapped::Folded;
            }
            ServerEvent::MessageAdded { message } => match message.role {
                Role::User => Event::UserMessage { message },
                Role::Tool => {
                    let outcome = self.outcome(&message);
                    Event::ToolResult { message, outcome }
                }
                Role::System | Role::Assistant => Event::SystemMessage { message },
                Role::Note => Event::NoteMessage { message },
            },
            ServerEvent::AssistantMessageStart => Event::AssistantStart,
            ServerEvent::AssistantTextDelta { text } => Event::TextDelta { text },
            ServerEvent::AssistantThinkingDelta { text } => Event::ThinkingDelta { text },
            ServerEvent::AssistantToolUseStart { id, name } => Event::ToolUseStart { id, name },
            ServerEvent::AssistantToolUseDelta { id, partial_json } => {
                Event::ToolUseDelta { id, partial_json }
            }
            ServerEvent::AssistantToolUseStop { id } => Event::ToolUseStop { id },
            ServerEvent::AssistantMessageFinished { message } => {
                Event::AssistantMessage { message }
            }
            ServerEvent::UsageUpdated {
                turn,
                session_total,
                last_context_tokens,
                session_cost,
                breakdown,
                spend,
            } => Event::Usage {
                turn,
                session_total,
                context_tokens: u64::from(last_context_tokens),
                session_cost,
                breakdown,
                spend,
            },
            ServerEvent::SubscriptionUsageUpdated { usage, provider } => {
                Event::RateLimit { usage, provider }
            }
            ServerEvent::CompactionStarted { trigger } => Event::Compaction {
                phase: CompactionPhase::Started,
                trigger,
                message: None,
                tokens_after: None,
                error: None,
            },
            ServerEvent::CompactionFinished {
                trigger,
                message,
                last_context_tokens,
            } => Event::Compaction {
                phase: CompactionPhase::Finished,
                trigger,
                message: Some(message),
                tokens_after: Some(last_context_tokens),
                error: None,
            },
            ServerEvent::CompactionFailed { trigger, error } => Event::Compaction {
                phase: CompactionPhase::Failed,
                trigger,
                message: None,
                tokens_after: None,
                error: Some(error),
            },
            ServerEvent::ToolOutputDelta {
                tool_use_id,
                text,
                skipped_bytes,
            } => Event::ToolProgress {
                tool_use_id,
                chunk: text,
                skipped_bytes,
            },
            ServerEvent::BatchApprovalRequested {
                session_id: id,
                items,
                held_allow,
            } if own(&id) => Event::ApprovalRequested {
                requests: items,
                held: held_allow,
            },
            ServerEvent::BatchApprovalResolved {
                session_id: id,
                approval_ids,
            } if own(&id) => Event::ApprovalResolved { approval_ids },
            ServerEvent::TurnCancelled { session_id: id } if own(&id) => Event::State {
                state: SessionState::Cancelling,
            },
            // The turn's `Result` says it, once the turn is over.
            ServerEvent::TurnLimitReached {
                session_id: id,
                max_turns,
            } if own(&id) => {
                self.turn.max_turns = Some(max_turns);
                return Mapped::Folded;
            }
            ServerEvent::TurnReady { session_id: id } if own(&id) => Event::State {
                state: SessionState::Idle,
            },
            ServerEvent::SessionClosed { session_id: id } if own(&id) => Event::State {
                state: SessionState::Closed,
            },
            ServerEvent::ChildSpawned {
                parent_session_id,
                child_session_id,
                agent,
                focus,
                parent_tool_use_id,
                surface,
            } if own(&parent_session_id) => Event::Subagent {
                phase: SubagentPhase::Spawned,
                child_session_id,
                agent,
                focus,
                parent_tool_use_id,
                surface,
                is_error: None,
                status: None,
            },
            ServerEvent::ChildFinished {
                parent_session_id,
                child_session_id,
                agent,
                focus,
                is_error,
                status,
            } if own(&parent_session_id) => Event::Subagent {
                phase: SubagentPhase::Finished,
                child_session_id,
                agent,
                focus,
                parent_tool_use_id: None,
                surface: SpawnSurface::default(),
                is_error: Some(is_error),
                status,
            },
            ServerEvent::SessionRewound {
                session_id: id,
                revision,
                removed_messages,
                messages,
                earlier,
                permission_mode,
                mode_stamp,
                usage_total,
                last_context_tokens,
                session_cost,
                provider,
                model,
                reasoning_effort,
                context_window,
                code,
                notice,
            } if own(&id) => Event::Rewound {
                revision,
                removed_messages,
                messages,
                earlier,
                permission_mode,
                mode_stamp,
                usage_total,
                last_context_tokens,
                session_cost,
                provider,
                model,
                reasoning_effort,
                context_window,
                code,
                notice,
            },
            ServerEvent::MessageInjected {
                message_index,
                key,
                source,
                note_kind,
                attach,
                lifetime,
                bytes,
            } => Event::MessageInjected {
                message_index,
                key,
                source,
                note_kind,
                attach,
                lifetime,
                bytes,
            },
            ServerEvent::HookPatched {
                tool_use_id,
                event,
                owner,
                change,
            } => Event::HookPatched {
                tool_use_id,
                event,
                owner,
                change,
            },
            ServerEvent::StatusChanged { status } => Event::Status { status },
            ServerEvent::Info { message } => Event::Notice { text: message },
            ServerEvent::ProviderRetry {
                attempt,
                max_retries,
                cause,
                status,
                reason,
                delay_ms,
                retry_at,
            } => Event::Retry {
                attempt,
                max_retries,
                cause,
                status,
                reason,
                delay_ms,
                retry_at,
            },
            ServerEvent::Error { message, .. } => Event::Error {
                code: "error".to_string(),
                message,
                retryable: false,
            },
            other => return Mapped::Push(other),
        };
        self.observe(&event);
        Mapped::Event(event)
    }

    /// Take note of an event of the stream, whether the mapper made it or
    /// the host sent it as it is (`SessionBus::send_event`).
    pub fn observe(&mut self, event: &Event) {
        let turn = &mut self.turn;
        if turn.started.is_none()
            && matches!(
                event,
                Event::UserMessage { .. } | Event::NoteMessage { .. } | Event::AssistantStart
            )
        {
            turn.started = Some(std::time::Instant::now());
        }
        match event {
            Event::AssistantMessage { message } => {
                turn.answers = turn.answers.saturating_add(1);
                turn.text = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
            }
            Event::Usage {
                turn: used,
                session_total,
                session_cost,
                ..
            } => {
                turn.usage.add(used);
                turn.session_usage = session_total.clone();
                turn.session_cost = *session_cost;
            }
            Event::ToolResult {
                message,
                outcome: ToolOutcome::Denied,
            } => {
                if let Some(report) = Report::of(message) {
                    turn.denials.push(Denial {
                        tool: report.tool,
                        args: report.args,
                        reason: report.output,
                    });
                }
            }
            Event::Error { code, message, .. } => {
                turn.error
                    .get_or_insert_with(|| (code.clone(), message.clone()));
            }
            Event::State {
                state: SessionState::Cancelling,
            } => turn.cancelled = true,
            _ => {}
        }
    }

    /// Forget what the turn in progress has seen, without a result. For work
    /// that held the session's slot and ended with no turn: a cancelled
    /// command, whose `TurnCancelled` would otherwise end the next turn as
    /// cancelled.
    pub fn discard_turn(&mut self) {
        self.turn = Default::default();
    }

    /// End the turn in progress: its result, built from what the mapper saw
    /// and `facts`. The next turn starts from nothing.
    pub fn finish_turn(&mut self, facts: &TurnFacts<'_>) -> TurnResult {
        let turn = std::mem::take(&mut self.turn);
        let (subtype, failure_kind, error) = if turn.cancelled {
            (
                ResultSubtype::Cancelled,
                None,
                Some("the turn was cancelled".to_string()),
            )
        } else if let Some(limit) = turn.max_turns {
            (
                ResultSubtype::Error,
                Some(FailureKind::MaxTurns),
                Some(format!("stopped at the limit of {limit} turns")),
            )
        } else if let Some((code, message)) = turn.error {
            (
                ResultSubtype::Error,
                Some(FailureKind::from_code(&code)),
                Some(message),
            )
        } else {
            (ResultSubtype::Success, None, None)
        };
        TurnResult {
            subtype,
            failure_kind,
            is_error: subtype != ResultSubtype::Success,
            error,
            result: turn.text,
            structured_output: None,
            num_turns: turn.answers,
            usage: turn.usage,
            session_usage: turn.session_usage,
            session_cost_usd: turn.session_cost,
            max_turns: turn.max_turns,
            permission_denials: turn.denials,
            provider: Some(facts.provider.to_string()),
            model: Some(facts.model.to_string()),
            resume: Some(facts.session_id.to_string()),
            duration_ms: turn.started.map_or(0, |at| {
                u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX)
            }),
        }
    }

    /// The outcome of the tool result in `message`, from the report and the
    /// denial sent before it.
    fn outcome(&mut self, message: &TranscriptMessage) -> ToolOutcome {
        let report = self.report.take();
        let denial = self.denial.take();
        let Some(result) = Report::of(message) else {
            return ToolOutcome::Interrupted;
        };
        if report.as_ref() != Some(&result) {
            return ToolOutcome::Interrupted;
        }
        if denial.as_ref() == Some(&result) {
            ToolOutcome::Denied
        } else {
            ToolOutcome::Ran
        }
    }
}

impl Report {
    /// The report the executor sends for the tool result in `message`.
    fn of(message: &TranscriptMessage) -> Option<Self> {
        message.content.iter().find_map(|block| match block {
            ContentBlock::ToolResult {
                output,
                is_error,
                tool_name,
                input,
                ..
            } => Some(Self {
                tool: tool_name.clone().unwrap_or_default(),
                args: input.clone().unwrap_or_default(),
                output: output.clone(),
                is_error: *is_error,
            }),
            _ => None,
        })
    }
}

impl SessionEvent {
    /// The protocol 1 events this event stands for, in the order a protocol
    /// 1 daemon sent them. A client that keeps the older shape (the headless
    /// stream output, a reducer written for it) reads the stream through
    /// this.
    pub fn to_server_events(&self) -> Vec<ServerEvent> {
        let session_id = || self.session_id.clone();
        let event = match &self.event {
            Event::UserMessage { message }
            | Event::SystemMessage { message }
            | Event::NoteMessage { message }
            | Event::ToolResult {
                message,
                outcome: ToolOutcome::Interrupted,
            } => ServerEvent::MessageAdded {
                message: message.clone(),
            },
            Event::ToolResult { message, outcome } => {
                let result = Report::of(message).unwrap_or(Report {
                    tool: String::new(),
                    args: serde_json::Value::Null,
                    output: String::new(),
                    is_error: false,
                });
                let mut events = Vec::with_capacity(3);
                if *outcome == ToolOutcome::Denied {
                    events.push(ServerEvent::ToolDenied {
                        tool: result.tool.clone(),
                        args: result.args.clone(),
                        reason: result.output.clone(),
                    });
                }
                events.push(ServerEvent::MessageAdded {
                    message: message.clone(),
                });
                events.push(if result.is_error {
                    ServerEvent::ToolError {
                        tool: result.tool,
                        args: result.args,
                        error: result.output,
                    }
                } else {
                    ServerEvent::ToolExecuted {
                        tool: result.tool,
                        args: result.args,
                        result: result.output,
                    }
                });
                return events;
            }
            Event::MessageInjected {
                message_index,
                key,
                source,
                note_kind,
                attach,
                lifetime,
                bytes,
            } => ServerEvent::MessageInjected {
                message_index: *message_index,
                key: key.clone(),
                source: source.clone(),
                note_kind: note_kind.clone(),
                attach: attach.clone(),
                lifetime: *lifetime,
                bytes: *bytes,
            },
            Event::HookPatched {
                tool_use_id,
                event,
                owner,
                change,
            } => ServerEvent::HookPatched {
                tool_use_id: tool_use_id.clone(),
                event: event.clone(),
                owner: owner.clone(),
                change: *change,
            },
            Event::AssistantStart => ServerEvent::AssistantMessageStart,
            Event::TextDelta { text } => ServerEvent::AssistantTextDelta { text: text.clone() },
            Event::ThinkingDelta { text } => {
                ServerEvent::AssistantThinkingDelta { text: text.clone() }
            }
            Event::ToolUseStart { id, name } => ServerEvent::AssistantToolUseStart {
                id: id.clone(),
                name: name.clone(),
            },
            Event::ToolUseDelta { id, partial_json } => ServerEvent::AssistantToolUseDelta {
                id: id.clone(),
                partial_json: partial_json.clone(),
            },
            Event::ToolUseStop { id } => ServerEvent::AssistantToolUseStop { id: id.clone() },
            Event::AssistantMessage { message } => ServerEvent::AssistantMessageFinished {
                message: message.clone(),
            },
            Event::ToolProgress {
                tool_use_id,
                chunk,
                skipped_bytes,
            } => ServerEvent::ToolOutputDelta {
                tool_use_id: tool_use_id.clone(),
                text: chunk.clone(),
                skipped_bytes: *skipped_bytes,
            },
            Event::ApprovalRequested { requests, held } => ServerEvent::BatchApprovalRequested {
                session_id: session_id(),
                items: requests.clone(),
                held_allow: held.clone(),
            },
            Event::ApprovalResolved { approval_ids } => ServerEvent::BatchApprovalResolved {
                session_id: session_id(),
                approval_ids: approval_ids.clone(),
            },
            Event::Subagent {
                phase: SubagentPhase::Spawned,
                child_session_id,
                agent,
                focus,
                parent_tool_use_id,
                surface,
                ..
            } => ServerEvent::ChildSpawned {
                parent_session_id: session_id(),
                child_session_id: child_session_id.clone(),
                agent: agent.clone(),
                focus: focus.clone(),
                parent_tool_use_id: parent_tool_use_id.clone(),
                surface: *surface,
            },
            Event::Subagent {
                phase: SubagentPhase::Finished,
                child_session_id,
                agent,
                focus,
                is_error,
                status,
                ..
            } => ServerEvent::ChildFinished {
                parent_session_id: session_id(),
                child_session_id: child_session_id.clone(),
                agent: agent.clone(),
                focus: focus.clone(),
                is_error: is_error.unwrap_or(false),
                status: *status,
            },
            Event::Usage {
                turn,
                session_total,
                context_tokens,
                session_cost,
                breakdown,
                spend,
            } => ServerEvent::UsageUpdated {
                turn: turn.clone(),
                session_total: session_total.clone(),
                last_context_tokens: u32::try_from(*context_tokens).unwrap_or(u32::MAX),
                session_cost: *session_cost,
                breakdown: breakdown.clone(),
                spend: spend.clone(),
            },
            Event::RateLimit { usage, provider } => ServerEvent::SubscriptionUsageUpdated {
                usage: usage.clone(),
                provider: provider.clone(),
            },
            Event::Compaction {
                phase,
                trigger,
                message,
                tokens_after,
                error,
            } => match (phase, message) {
                (CompactionPhase::Started, _) => {
                    ServerEvent::CompactionStarted { trigger: *trigger }
                }
                (CompactionPhase::Finished, Some(message)) => ServerEvent::CompactionFinished {
                    trigger: *trigger,
                    message: message.clone(),
                    last_context_tokens: tokens_after.unwrap_or(0),
                },
                (CompactionPhase::Finished, None) | (CompactionPhase::Failed, _) => {
                    ServerEvent::CompactionFailed {
                        trigger: *trigger,
                        error: error.clone().unwrap_or_default(),
                    }
                }
            },
            Event::State {
                state: SessionState::Idle,
            } => ServerEvent::TurnReady {
                session_id: session_id(),
            },
            Event::State {
                state: SessionState::Closed,
            } => ServerEvent::SessionClosed {
                session_id: session_id(),
            },
            Event::Status { status } => ServerEvent::StatusChanged {
                status: status.clone(),
            },
            Event::Notice { text } => ServerEvent::Info {
                message: text.clone(),
            },
            Event::Retry {
                attempt,
                max_retries,
                cause,
                status,
                reason,
                delay_ms,
                retry_at,
            } => ServerEvent::ProviderRetry {
                attempt: *attempt,
                max_retries: *max_retries,
                cause: *cause,
                status: *status,
                reason: reason.clone(),
                delay_ms: *delay_ms,
                retry_at: *retry_at,
            },
            Event::Error { message, .. } => ServerEvent::Error {
                message: message.clone(),
                code: None,
            },
            Event::State {
                state: SessionState::Cancelling,
            } => ServerEvent::TurnCancelled {
                session_id: session_id(),
            },
            Event::Rewound {
                revision,
                removed_messages,
                messages,
                earlier,
                permission_mode,
                mode_stamp,
                usage_total,
                last_context_tokens,
                session_cost,
                provider,
                model,
                reasoning_effort,
                context_window,
                code,
                notice,
            } => ServerEvent::SessionRewound {
                session_id: session_id(),
                revision: *revision,
                removed_messages: *removed_messages,
                messages: messages.clone(),
                earlier: *earlier,
                permission_mode: permission_mode.clone(),
                mode_stamp: mode_stamp.clone(),
                usage_total: usage_total.clone(),
                last_context_tokens: *last_context_tokens,
                session_cost: *session_cost,
                provider: provider.clone(),
                model: model.clone(),
                reasoning_effort: *reasoning_effort,
                context_window: *context_window,
                code: code.clone(),
                notice: notice.clone(),
            },
            // A turn that stopped at its limit is the one result protocol 1
            // had an event for. The others had none.
            Event::Result(TurnResult {
                failure_kind: Some(FailureKind::MaxTurns),
                max_turns,
                ..
            }) => ServerEvent::TurnLimitReached {
                session_id: session_id(),
                max_turns: max_turns.unwrap_or(0),
            },
            Event::Result(_) | Event::Init(_) => return Vec::new(),
        };
        vec![event]
    }
}

pub use rb_schema::time::{rfc3339, rfc3339_now, unix_ms_now};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn tool_message(output: &str, is_error: bool) -> TranscriptMessage {
        TranscriptMessage::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                output: output.into(),
                is_error,
                tool_name: Some("shell".into()),
                input: Some(json!({ "command": "ls" })),
                display: None,
                modified_by: Vec::new(),
                cleared_at: None,
                images: Vec::new(),
            }],
        )
    }

    /// Feed `events` to one mapper and read the stream back through
    /// `to_server_events`.
    fn through_the_stream(events: Vec<ServerEvent>) -> (Vec<Event>, Vec<Value>) {
        let mut mapper = EventMapper::default();
        let mut stream = Vec::new();
        let mut back = Vec::new();
        for event in events {
            if let Mapped::Event(event) = mapper.map("s1", event) {
                let wrapped = SessionEvent {
                    v: crate::EVENT_VERSION,
                    seq: stream.len() as u64 + 1,
                    ts: None,
                    session_id: "s1".into(),
                    turn_id: None,
                    parent_tool_use_id: None,
                    event: event.clone(),
                    wire: Wire::default(),
                };
                back.extend(
                    wrapped
                        .to_server_events()
                        .iter()
                        .map(|e| serde_json::to_value(e).unwrap()),
                );
                stream.push(event);
            }
        }
        (stream, back)
    }

    fn values(events: &[ServerEvent]) -> Vec<Value> {
        events
            .iter()
            .map(|e| serde_json::to_value(e).unwrap())
            .collect()
    }

    #[test]
    fn a_reported_result_crosses_once_and_reads_back_as_message_and_report() {
        let message = tool_message("a b\n", false);
        let report = ServerEvent::ToolExecuted {
            tool: "shell".into(),
            args: json!({ "command": "ls" }),
            result: "a b\n".into(),
        };
        let added = ServerEvent::MessageAdded {
            message: message.clone(),
        };
        let (stream, back) = through_the_stream(vec![report.clone(), added.clone()]);
        assert!(matches!(
            stream.as_slice(),
            [Event::ToolResult {
                outcome: ToolOutcome::Ran,
                ..
            }]
        ));
        assert_eq!(back, values(&[added, report]));
    }

    #[test]
    fn a_denied_call_reads_back_with_its_denial() {
        let reason = "Tool call denied: no one is present to approve it.";
        let args = json!({ "command": "ls" });
        let denied = ServerEvent::ToolDenied {
            tool: "shell".into(),
            args: args.clone(),
            reason: reason.into(),
        };
        let error = ServerEvent::ToolError {
            tool: "shell".into(),
            args,
            error: reason.into(),
        };
        let added = ServerEvent::MessageAdded {
            message: tool_message(reason, true),
        };
        let (stream, back) = through_the_stream(vec![denied.clone(), error.clone(), added.clone()]);
        assert!(matches!(
            stream.as_slice(),
            [Event::ToolResult {
                outcome: ToolOutcome::Denied,
                ..
            }]
        ));
        assert_eq!(back, values(&[denied, added, error]));
    }

    #[test]
    fn a_call_answered_without_a_report_is_interrupted() {
        let added = ServerEvent::MessageAdded {
            message: tool_message("interrupted", true),
        };
        let (stream, back) = through_the_stream(vec![added.clone()]);
        assert!(matches!(
            stream.as_slice(),
            [Event::ToolResult {
                outcome: ToolOutcome::Interrupted,
                ..
            }]
        ));
        assert_eq!(back, values(&[added]));
    }

    #[test]
    fn a_report_for_another_result_does_not_pair() {
        let stale = ServerEvent::ToolError {
            tool: "shell".into(),
            args: json!({}),
            error: "other".into(),
        };
        let added = ServerEvent::MessageAdded {
            message: tool_message("interrupted", true),
        };
        let (stream, _) = through_the_stream(vec![stale, added]);
        assert!(matches!(
            stream.as_slice(),
            [Event::ToolResult {
                outcome: ToolOutcome::Interrupted,
                ..
            }]
        ));
    }

    fn facts() -> TurnFacts<'static> {
        TurnFacts {
            session_id: "s1",
            provider: "fake",
            model: "fake-1",
        }
    }

    fn usage(input: u32, output: u32) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            ..Usage::default()
        }
    }

    fn answered(mapper: &mut EventMapper, text: &str, turn: Usage, total: Usage, cost: f64) {
        let message = TranscriptMessage::new(
            Role::Assistant,
            vec![ContentBlock::Text { text: text.into() }],
        );
        mapper.map("s1", ServerEvent::AssistantMessageFinished { message });
        mapper.map(
            "s1",
            ServerEvent::UsageUpdated {
                turn,
                session_total: total,
                last_context_tokens: 0,
                session_cost: Some(cost),
                breakdown: None,
                spend: None,
            },
        );
    }

    #[test]
    fn a_finished_turn_reports_its_last_text_and_what_it_used() {
        let mut mapper = EventMapper::default();
        mapper.map(
            "s1",
            ServerEvent::MessageAdded {
                message: TranscriptMessage::user_text("go"),
            },
        );
        answered(&mut mapper, "looking", usage(10, 2), usage(10, 2), 0.01);
        answered(&mut mapper, "all done", usage(30, 5), usage(40, 7), 0.03);

        let result = mapper.finish_turn(&facts());

        assert_eq!(result.subtype, ResultSubtype::Success);
        assert_eq!(result.failure_kind, None);
        assert!(!result.is_error);
        assert_eq!(result.result, "all done");
        assert_eq!(result.num_turns, 2);
        assert_eq!(result.usage, usage(40, 7));
        assert_eq!(result.session_usage, usage(40, 7));
        assert_eq!(result.session_cost_usd, Some(0.03));
        assert_eq!(result.resume.as_deref(), Some("s1"));
        assert_eq!(result.provider.as_deref(), Some("fake"));

        // The next turn starts from nothing.
        let next = mapper.finish_turn(&facts());
        assert_eq!((next.result.as_str(), next.num_turns), ("", 0));
        assert_eq!(next.usage, Usage::default());
    }

    #[test]
    fn a_cancel_a_limit_and_an_error_end_a_turn_with_their_own_kind() {
        let mut mapper = EventMapper::default();
        mapper.map(
            "s1",
            ServerEvent::TurnCancelled {
                session_id: "s1".into(),
            },
        );
        let cancelled = mapper.finish_turn(&facts());
        assert_eq!(cancelled.subtype, ResultSubtype::Cancelled);
        assert!(cancelled.is_error);
        assert_eq!(cancelled.failure_kind, None);

        let limit = ServerEvent::TurnLimitReached {
            session_id: "s1".into(),
            max_turns: 4,
        };
        assert!(matches!(mapper.map("s1", limit), Mapped::Folded));
        let limited = mapper.finish_turn(&facts());
        assert_eq!(limited.subtype, ResultSubtype::Error);
        assert_eq!(limited.failure_kind, Some(FailureKind::MaxTurns));
        assert_eq!(limited.max_turns, Some(4));

        mapper.observe(&Event::Error {
            code: "auth_error".into(),
            message: "HTTP 401".into(),
            retryable: false,
        });
        mapper.map(
            "s1",
            ServerEvent::Error {
                message: "second".into(),
                code: None,
            },
        );
        let failed = mapper.finish_turn(&facts());
        assert_eq!(failed.failure_kind, Some(FailureKind::AuthError));
        assert_eq!(failed.error.as_deref(), Some("HTTP 401"));

        // An error with no tag of its own is the daemon's.
        mapper.map(
            "s1",
            ServerEvent::Error {
                message: "boom".into(),
                code: None,
            },
        );
        let untagged = mapper.finish_turn(&facts());
        assert_eq!(untagged.failure_kind, Some(FailureKind::Internal));
    }

    #[test]
    fn a_cancel_wins_over_the_error_it_causes() {
        let mut mapper = EventMapper::default();
        mapper.map(
            "s1",
            ServerEvent::TurnCancelled {
                session_id: "s1".into(),
            },
        );
        mapper.observe(&Event::Error {
            code: "provider_error".into(),
            message: "stream cut".into(),
            retryable: false,
        });
        assert_eq!(
            mapper.finish_turn(&facts()).subtype,
            ResultSubtype::Cancelled
        );
    }

    #[test]
    fn denied_calls_are_listed_in_the_result() {
        let reason = "Tool call denied: no one is present to approve it.";
        let args = json!({ "command": "ls" });
        let mut mapper = EventMapper::default();
        mapper.map(
            "s1",
            ServerEvent::ToolDenied {
                tool: "shell".into(),
                args: args.clone(),
                reason: reason.into(),
            },
        );
        mapper.map(
            "s1",
            ServerEvent::ToolError {
                tool: "shell".into(),
                args: args.clone(),
                error: reason.into(),
            },
        );
        mapper.map(
            "s1",
            ServerEvent::MessageAdded {
                message: tool_message(reason, true),
            },
        );

        let result = mapper.finish_turn(&facts());

        assert_eq!(
            result.permission_denials,
            vec![Denial {
                tool: "shell".into(),
                args,
                reason: reason.into(),
            }]
        );
    }

    #[test]
    fn a_cancel_reads_back_in_protocol_one_as_it_did() {
        let cancelled = ServerEvent::TurnCancelled {
            session_id: "s1".into(),
        };
        let (stream, back) = through_the_stream(vec![cancelled.clone()]);
        assert!(matches!(
            stream.as_slice(),
            [Event::State {
                state: SessionState::Cancelling
            }]
        ));
        assert_eq!(back, values(&[cancelled]));
    }

    #[test]
    fn a_result_reads_back_as_the_limit_event_and_nothing_else() {
        let mut mapper = EventMapper::default();
        let wrap = |event: Event| SessionEvent {
            v: crate::EVENT_VERSION,
            seq: 1,
            ts: None,
            session_id: "s1".into(),
            turn_id: None,
            parent_tool_use_id: None,
            event,
            wire: Wire::default(),
        };

        let success = mapper.finish_turn(&facts());
        assert!(wrap(Event::Result(success)).to_server_events().is_empty());

        mapper.map(
            "s1",
            ServerEvent::TurnLimitReached {
                session_id: "s1".into(),
                max_turns: 2,
            },
        );
        let limited = mapper.finish_turn(&facts());
        assert_eq!(
            values(&wrap(Event::Result(limited)).to_server_events()),
            values(&[ServerEvent::TurnLimitReached {
                session_id: "s1".into(),
                max_turns: 2,
            }])
        );
    }

    #[test]
    fn events_of_another_session_are_pushed() {
        let mut mapper = EventMapper::default();
        for event in [
            ServerEvent::TurnReady {
                session_id: "s2".into(),
            },
            ServerEvent::ChildSpawned {
                parent_session_id: "s2".into(),
                child_session_id: "s3".into(),
                agent: "a".into(),
                focus: None,
                parent_tool_use_id: None,
                surface: SpawnSurface::Inline,
            },
            ServerEvent::JobList {
                session_id: "s1".into(),
                jobs: Vec::new(),
            },
        ] {
            assert!(matches!(mapper.map("s1", event), Mapped::Push(_)));
        }
    }
}
