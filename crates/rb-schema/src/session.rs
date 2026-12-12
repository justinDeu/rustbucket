//! Session records: what the store persists for a session, the roots it may
//! work in, and the summary a listing shows.

use crate::model::{NoteRender, ReasoningEffort};
use crate::status::ContextBreakdown;
use crate::time::unix_ms_now;
use crate::transcript::{MonitorStatus, TranscriptMessage, now_unix};
use crate::usage::{ModelPricing, ModelUsage, ResponseSpend, Usage};
use serde::{Deserialize, Serialize, Serializer};
use std::cell::Cell;
use std::collections::BTreeMap;
use uuid::Uuid;

/// What a root allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootAccess {
    /// Files may be read, searched and listed, not changed. What approving a
    /// read outside the workspace adds.
    Read,
    /// Files may also be written and edited. What `/add-dir` and an approved
    /// write add.
    ReadWrite,
}

/// An extra directory a session may work in, stored in the session record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRoot {
    /// Canonical path, as UTF-8 so the session file stays valid JSON.
    pub path: String,
    pub access: RootAccess,
}

/// Who named a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    /// The user, with `/rename` or `rustbucket sessions rename`. Nothing replaces it
    /// but another name from the user.
    #[default]
    User,
    /// A plugin or the daemon, from the conversation. A name from the user
    /// takes its place, and it never takes the place of one.
    Auto,
}

/// The name of a session and where it came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTitle {
    pub text: String,
    #[serde(default)]
    pub source: TitleSource,
}

impl SessionTitle {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            source: TitleSource::User,
        }
    }

    pub fn auto(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            source: TitleSource::Auto,
        }
    }
}

/// The kind of the entry `rb.session.state` writes: its data is
/// `{ "key": ..., "value": ... }`. A plugin cannot append this kind itself.
pub const STATE_ENTRY_KIND: &str = "__state";

/// A record a plugin keeps in a session, anchored between two messages. It is
/// never sent to a model. A rewind that cuts the transcript before the anchor
/// removes it, so what a plugin kept follows the conversation back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEntry {
    /// The owner that wrote it: `plugin:<name>`, `user` or `project`.
    pub plugin: String,
    /// `[a-z0-9_.-]{1,64}`, or [`STATE_ENTRY_KIND`].
    pub kind: String,
    /// How many messages the transcript held when the entry was written. The
    /// entry sits after message `at_message` (1-based) and before the next,
    /// and stays through a rewind that keeps that many messages.
    pub at_message: usize,
    pub data: serde_json::Value,
}

/// What an export of a session is written as.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    /// A document to read, with the conversation as headings.
    #[default]
    Markdown,
    /// Data to process, one JSON value per line: a `session` line, then one
    /// `message` line per transcript message. The lines are the transcript
    /// types of this crate, not the session log's own records.
    Jsonl,
}

impl ExportFormat {
    /// The extension of a file in this format.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Jsonl => "jsonl",
        }
    }
}

/// How the TUI should surface this spawn to the user.
///
/// `Inline` — the spawn is part of the parent's tool call (a sub-
/// agent the lead delegates to and immediately awaits). The TUI
/// renders compact start/finish status lines in the parent's
/// transcript and does NOT open a separate pane or attach to the
/// child session. Sub-agents are short-lived and have no messaging
/// surface; their output reaches the user via the parent's
/// tool_result.
///
/// `Pane` — the spawn is a long-running team member or pipeline node
/// that the user is expected to watch directly. In tmux, the TUI
/// shells out to `tmux split-window -d "rustbucket attach <id>"`; outside
/// tmux it prints the attach command so the user can open one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SpawnSurface {
    #[default]
    Inline,
    Pane,
}

/// Which workspace a child agent runs in.
///
/// `Shared` (the default) — the child works in the parent's workspace, with
/// the parent's directories.
///
/// `Worktree` — the child works in a private copy of the parent's workspace
/// root, made at spawn from the shadow snapshot: a detached git worktree of
/// the snapshot's tree, under the data directory. The parent's files are
/// untouched until the child's changes are applied.
///
/// `ProjectWorktree` — a new branch of the parent's Git repository from
/// its committed HEAD. The child keeps its commits and its own index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SpawnIsolation {
    #[default]
    Shared,
    Worktree,
    ProjectWorktree,
}

impl SpawnIsolation {
    /// The word hooks and payloads carry.
    pub fn label(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Worktree => "worktree",
            Self::ProjectWorktree => "project_worktree",
        }
    }
}

thread_local! {
    /// While set, `SessionRecord` serializes `messages` as an empty list.
    /// The session log keeps messages as separate records and stores the
    /// rest of the record as "meta". Producing meta through serde, not a
    /// hand-written field list, means a field added to the record later is
    /// persisted without anyone touching the store.
    static META_ONLY: Cell<bool> = const { Cell::new(false) };
}

fn serialize_messages<S: Serializer>(
    messages: &[TranscriptMessage],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if META_ONLY.get() {
        serializer.collect_seq(std::iter::empty::<&TranscriptMessage>())
    } else {
        serializer.collect_seq(messages)
    }
}

/// Lightweight persisted record of a daemon-side monitor (issue #94). The live
/// timer + cancel token are in-memory only (they cannot survive a restart);
/// this is the durable trace so a resumed session can retire any monitor that
/// was still `armed` when the daemon went down.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MonitorRecord {
    pub id: String,
    pub command: String,
    pub status: MonitorStatus,
    pub created_at: u64,
    #[serde(default)]
    pub finished_at: Option<u64>,
}

/// The settings a user turn started under, for rewinding. A record keeps one
/// only where they differ from the turn before, so a long session that never
/// changes model or mode carries a single entry. What a transcript prefix ran
/// under is the last entry anchored inside it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSettings {
    /// The user message of the first turn these settings applied to.
    pub message_id: String,
    pub provider: String,
    pub model: String,
    /// The session's own choice. `None` followed the agent definition and
    /// the config default, and still does after a rewind to this entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Permission mode.
    pub mode: String,
}

/// Who gave a session self-dev rights.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SelfDevSource {
    /// `rustbucket --self-dev`, for a new or a resumed session.
    Flag,
    /// `/selfdev on`, typed in the TUI.
    Slash,
    /// An older build granted the rights by itself to a trusted Rustbucket
    /// checkout. Kept only so a record that names it still parses: a session
    /// that opens with such a grant loses it.
    TrustedCheckout,
}

/// A session's self-dev rights: its agent may build Rustbucket in
/// `workspace` and move the daemon onto the binary with `selfdev_reload`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfDevGrant {
    /// The checkout the candidate binaries must come from, canonical.
    pub workspace: String,
    pub granted_by: SelfDevSource,
    /// Unix seconds.
    pub granted_at: u64,
}

/// A turn waiting on one of its tool calls across a daemon swap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkedCall {
    /// The `tool_use` id whose result the swap's outcome becomes.
    pub call_id: String,
    /// Unix seconds.
    pub since: u64,
    /// The swap the call waits for, from its receipt. Only that swap's
    /// outcome answers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

/// The Git checkout observed when a conversation started. Resuming a
/// conversation never checks this revision out or moves a branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCheckout {
    pub root: String,
    /// Absent at a detached HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub revision: String,
}

/// Where a forked session came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLineage {
    /// The session the transcript was copied from. It is not changed.
    pub parent_session_id: String,
    /// The first message of the parent that was left out, a user turn. `None`
    /// when the whole conversation was copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_before_message_id: Option<String>,
    /// Number of user turns inherited at fork time, even if the source
    /// was later rewound or the fork copied the whole conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied_turns: Option<usize>,
    pub forked_at: u64,
}

/// Trusted input captured at the owner admission boundary, before mentions
/// and hooks can change the message shown to a model.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnerInput {
    pub message_id: String,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub provider_name: String,
    pub model_name: String,
    #[serde(default, serialize_with = "serialize_messages")]
    pub messages: Vec<TranscriptMessage>,
    /// Owner-admitted text, keyed by the transcript id. Legacy user-role messages
    /// have no entry and confer no authorization. Never populate this from a
    /// transcript role, a model response, or a plugin-supplied message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_inputs: Vec<OwnerInput>,
    /// The turn is parked on a tool call that waits for a daemon swap
    /// (`selfdev_reload`). The daemon that runs after the swap, or the old
    /// one after a rollback, writes the call's result and continues the
    /// turn. Lifecycle state, never owner input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<ParkedCall>,
    /// The session may move its daemon onto a binary its agent built. Only
    /// the owner grants it, and child agents never inherit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selfdev: Option<SelfDevGrant>,
    #[serde(default)]
    pub working_dir: Option<String>,
    /// Directories besides `working_dir` the file tools may use: added with
    /// `--add-dir`, `/add-dir`, the `add_dirs` config key, or approved for
    /// the session. Kept with the session so a resume has the same scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_roots: Vec<WorkspaceRoot>,
    #[serde(default)]
    pub usage_total: Usage,
    #[serde(default)]
    pub last_context_tokens: u32,
    /// Where the tokens of the last request went, as it was assembled. Kept
    /// so a session that resumes starts from it. `None` until a request has
    /// been made, and after a compaction or a rewind reshaped the
    /// conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_breakdown: Option<ContextBreakdown>,
    /// One row per model response the session has paid for, oldest first:
    /// what answered, what it used and what it cost. The log takes each as
    /// a `spend` record of its own, so the list never rides in a meta
    /// record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spend: Vec<ResponseSpend>,
    /// What the session has cost in US dollars, summed per response at the
    /// price of the model that answered it. `None` once a response could not
    /// be priced, and for sessions that predate the figure while they hold
    /// usage, because a partial sum would read as a real one.
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// What each model that answered used and cost, in the order they first
    /// answered. Responses booked before the field existed are in the totals
    /// above and in no entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_usage: Vec<ModelUsage>,
    /// Monitors registered in this session. Persisted so a restart can retire
    /// stale ones; empty on older session files (`serde(default)`).
    #[serde(default)]
    pub monitors: Vec<MonitorRecord>,
    /// Reasoning effort chosen for this session with `SetReasoningEffort`.
    /// `None` follows the agent definition, then the config default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Mode explicitly chosen for this session. Absent on older records, so
    /// the current Lua-configured default applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// The session's name. The store owns the persisted title: a rename
    /// must work while a turn holds this record, so `save` never writes this
    /// field and `load` fills it in as a mirror. Read `text::display_title`
    /// for what to show, which falls back to the first user message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<SessionTitle>,
    /// The session that spawned this one. Set for child agent sessions,
    /// which the picker and `sessions ls` hide by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// How many times a daemon has opened the session's event stream. It
    /// is the high part of every event's `seq`, so the numbers keep rising
    /// across daemon restarts. Zero on files written before it existed.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub event_epoch: u32,
    /// Set for a session made by forking another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<SessionLineage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<SessionCheckout>,
    /// How many times the transcript was cut back by a rewind. See
    /// [`SessionRecord::history_revision`].
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub revision: u64,
    /// What each stretch of user turns ran under, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turn_settings: Vec<TurnSettings>,
    /// How note messages render for each model the session sent notes to,
    /// by model id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub note_render: BTreeMap<String, NoteRender>,
    /// What plugins keep in the session, oldest first. The store owns the
    /// persisted list, as it owns the title: a plugin writes while a turn
    /// holds this record, so `save` never writes this field and `load` fills
    /// it in as a mirror. Read it from a record the store returned, and ask
    /// the store for the live list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<PluginEntry>,
    /// The system prompt the session assembled, replayed until `/reload` or
    /// a compaction assembles it again. The log keeps it in records of its
    /// own, written when it changes: it is large and the meta records are
    /// rewritten whole on every change.
    #[serde(default, skip_serializing_if = "skip_prompt")]
    pub prompt: Option<crate::prompt::PromptSnapshot>,
    /// What the spawn of a child session fixed, so a finished child can be
    /// resumed in this session with its history. `None` for a lead session
    /// and for children spawned before the field existed, which cannot be
    /// resumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<SavedSpawn>,
    /// Where a reload or a compaction assembled the prompt again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt_epochs: Vec<crate::prompt::PromptEpoch>,
}

/// The meta leaves the prompt out, as it does the messages: serializing it
/// on every save only to drop it would cost the most of the whole record.
fn skip_prompt(prompt: &Option<crate::prompt::PromptSnapshot>) -> bool {
    prompt.is_none() || META_ONLY.get()
}

/// What a child session's spawn fixed, written when the child starts so a
/// finished child can run another turn in the same session: the agent
/// definition it ran as, the alias its parent addresses it by, and whether
/// it was forked from the parent's transcript. A resume re-derives its
/// authority; nothing here resurrects it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedSpawn {
    /// The agent definition the child ran as.
    pub agent: String,
    /// The alias the parent addressed the run by, besides the session id.
    pub alias: String,
    /// The run's focus line, as the roster shows it.
    pub focus: String,
    /// The schema the child's recorded result follows, when the spawn asked
    /// for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
    /// The child was forked from the parent's transcript. A resume stays a
    /// fork: its prompt and history are the parent's prefix.
    #[serde(default)]
    pub fork: bool,
    /// The workspace the child runs in. A resume keeps the first run's: the
    /// child's session history was made in that workspace, and a worktree
    /// child's working directory is its own copy.
    #[serde(default)]
    pub isolation: SpawnIsolation,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

impl SessionRecord {
    pub fn new(provider_name: &str, model_name: &str, cwd: &str) -> Self {
        let now = now_unix();

        Self {
            id: Uuid::new_v4().to_string(),
            created_at: now,
            updated_at: now,
            provider_name: provider_name.to_string(),
            model_name: model_name.to_string(),
            messages: Vec::new(),
            owner_inputs: Vec::new(),
            parked: None,
            selfdev: None,
            working_dir: Some(cwd.to_string()),
            workspace_roots: Vec::new(),
            usage_total: Usage::default(),
            last_context_tokens: 0,
            context_breakdown: None,
            spend: Vec::new(),
            cost_usd: Some(0.0),
            model_usage: Vec::new(),
            monitors: Vec::new(),
            reasoning_effort: None,
            permission_mode: None,
            title: None,
            parent_id: None,
            event_epoch: 0,
            lineage: None,
            checkout: None,
            revision: 0,
            turn_settings: Vec::new(),
            note_render: BTreeMap::new(),
            entries: Vec::new(),
            prompt: None,
            prompt_epochs: Vec::new(),
            spawn: None,
        }
    }

    pub fn owner_intent(&self) -> impl Iterator<Item = &OwnerInput> {
        self.owner_inputs.iter().filter(|input| {
            self.messages.iter().any(|message| {
                message.id == input.message_id && message.role == crate::transcript::Role::User
            })
        })
    }

    /// A number that differs whenever the transcript or its history differs
    /// from what a client last listed. The messages only grow between
    /// rewinds, so the count tells appends apart, and the rewind count in
    /// the high half tells a rewind followed by as many new messages from
    /// the transcript the client saw.
    pub fn history_revision(&self) -> u64 {
        (self.revision << 32) | (self.messages.len() as u64 & u64::from(u32::MAX))
    }

    /// Everything but the messages, as JSON. This is what the session log
    /// stores in its header and in each meta record.
    #[doc(hidden)]
    pub fn meta_json(&self) -> serde_json::Value {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                META_ONLY.set(false);
            }
        }
        META_ONLY.set(true);
        let _reset = Reset;
        let mut value = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        if let Some(object) = value.as_object_mut() {
            object.remove("messages");
        }
        value
    }

    /// Book one response of `provider`/`model` against the session: its
    /// tokens into the total and into the model's own entry, its cost, at
    /// `price`, into both costs, and a row into the spend ledger. The row is
    /// handed back, so the caller's usage event can carry it.
    pub fn book_response(
        &mut self,
        provider: &str,
        model: &str,
        price: &ModelPricing,
        turn: &Usage,
    ) -> ResponseSpend {
        let turn_cost = if turn.total_tokens() == 0 {
            Some(0.0)
        } else {
            price.cost(turn)
        };
        // A session saved before the figure existed has a total only while
        // it holds no usage.
        let before = self
            .cost_usd
            .or_else(|| (self.usage_total.total_tokens() == 0).then_some(0.0));
        self.cost_usd = before.zip(turn_cost).map(|(a, b)| a + b);
        self.usage_total.add(turn);

        let index = match self
            .model_usage
            .iter()
            .position(|m| m.provider == provider && m.model == model)
        {
            Some(index) => index,
            None => {
                self.model_usage.push(ModelUsage {
                    provider: provider.to_string(),
                    model: model.to_string(),
                    usage: Usage::default(),
                    cost_usd: Some(0.0),
                });
                self.model_usage.len() - 1
            }
        };
        let entry = &mut self.model_usage[index];
        entry.usage.add(turn);
        entry.cost_usd = entry.cost_usd.zip(turn_cost).map(|(a, b)| a + b);

        let row = ResponseSpend {
            at_ms: unix_ms_now(),
            provider: provider.to_string(),
            model: model.to_string(),
            usage: turn.clone(),
            cost_usd: turn_cost,
        };
        self.spend.push(row.clone());
        row
    }

    pub fn touch(&mut self) {
        self.updated_at = now_unix();
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub provider_name: String,
    pub model_name: String,
    pub working_dir: Option<String>,
    pub message_count: usize,
    /// The session's name. `None` until someone names it.
    #[serde(default)]
    pub title: Option<SessionTitle>,
    /// The first user message on one line, cut to 200 characters. What a
    /// list shows for a session with no title, and what a text filter
    /// searches besides the title.
    #[serde(default)]
    pub first_prompt: String,
    /// The start of the last assistant text, on one line.
    #[serde(default)]
    pub preview: String,
    /// Set for a session a parent agent spawned.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// The session this one was forked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<SessionCheckout>,
    /// How many interactive clients are attached to it now: a terminal UI or
    /// another client with a person at it, not a headless run. Zero for a
    /// session the daemon has not open.
    #[serde(default)]
    pub clients: u32,
}

/// What opened a session, as a daemon plugin hears it in `session.opened`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOrigin {
    /// The terminal UI.
    Tui,
    /// `rustbucket run`: a client with no person at the other end.
    Headless,
    /// Any other client of the socket.
    #[default]
    Client,
    /// A child agent a parent session spawned.
    Child,
}

/// One session as `rb.sessions.info` reports it (`lua-api.md` 21.3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    /// The session's name, `None` until someone names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_source: Option<TitleSource>,
    pub cwd: String,
    /// The root of the project `cwd` is in, when it is in one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<ReasoningEffort>,
    /// The permission mode. Empty for a session the daemon has not open.
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// The top-level session of a child's tree, the session's own id at top
    /// level.
    pub root_session_id: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub usage: Usage,
    pub context_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    pub message_count: usize,
    /// Whether the workspace's project code may load for this session.
    pub trusted: bool,
    /// Interactive clients attached now, as [`SessionSummary::clients`].
    pub clients: u32,
    /// Whether the daemon has the session open.
    pub active: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_file_without_roots_loads_with_none() {
        let mut value = serde_json::to_value(SessionRecord::new("p", "m", "/w")).unwrap();
        value.as_object_mut().unwrap().remove("workspace_roots");
        let record: SessionRecord = serde_json::from_value(value).expect("older file loads");
        assert!(record.workspace_roots.is_empty());
    }

    #[test]
    fn workspace_roots_round_trip_and_stay_off_the_file_when_empty() {
        let mut record = SessionRecord::new("p", "m", "/w");
        let json = serde_json::to_string(&record).unwrap();
        assert!(!json.contains("workspace_roots"), "{json}");

        record.workspace_roots.push(WorkspaceRoot {
            path: "/srv/docs".to_string(),
            access: RootAccess::Read,
        });
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains(r#""access":"read""#), "{json}");
        let back: SessionRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back.workspace_roots, record.workspace_roots);
    }

    #[test]
    fn a_title_without_a_source_is_the_users() {
        let title: SessionTitle = serde_json::from_str(r#"{"text":"Release prep"}"#).unwrap();
        assert_eq!(title, SessionTitle::user("Release prep"));
        let auto = serde_json::to_string(&SessionTitle::auto("Fix the parser")).unwrap();
        assert_eq!(auto, r#"{"text":"Fix the parser","source":"auto"}"#);
    }

    #[test]
    fn a_session_summary_from_an_older_daemon_still_decodes() {
        let old = r#"{"id":"s1","created_at":1,"updated_at":2,"provider_name":"p","model_name":"m","working_dir":"/w","message_count":3}"#;
        let summary: SessionSummary = serde_json::from_str(old).unwrap();
        assert_eq!(summary.title, None);
        assert_eq!(summary.first_prompt, "");
        assert_eq!(summary.preview, "");
        assert_eq!(summary.parent_id, None);
    }

    fn usage(input: u32, output: u32) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            ..Usage::default()
        }
    }

    const PRICED: ModelPricing = ModelPricing::PerToken {
        input: 3.0,
        output: 15.0,
        cache_read: None,
        cache_write: None,
    };

    #[test]
    fn a_response_goes_to_the_total_and_to_its_models_entry() {
        let mut record = SessionRecord::new("p", "m", "/w");
        record.book_response("anthropic", "sonnet", &PRICED, &usage(1_000_000, 0));
        record.book_response("openai", "gpt", &ModelPricing::Subscription, &usage(500, 5));
        record.book_response("anthropic", "sonnet", &PRICED, &usage(0, 1_000_000));

        assert_eq!(record.usage_total.input_tokens, 1_000_500);
        assert_eq!(record.cost_usd, Some(18.0));
        let [sonnet, gpt] = record.model_usage.as_slice() else {
            panic!("{:?}", record.model_usage);
        };
        assert_eq!(
            (sonnet.provider.as_str(), sonnet.model.as_str()),
            ("anthropic", "sonnet")
        );
        assert_eq!(sonnet.usage.input_tokens, 1_000_000);
        assert_eq!(sonnet.usage.output_tokens, 1_000_000);
        assert_eq!(sonnet.cost_usd, Some(18.0));
        assert_eq!(gpt.usage.total_tokens(), 505);
        assert_eq!(gpt.cost_usd, Some(0.0));
    }

    #[test]
    fn the_same_model_name_on_two_providers_is_two_entries() {
        let mut record = SessionRecord::new("p", "m", "/w");
        record.book_response("a", "same", &PRICED, &usage(10, 0));
        record.book_response("b", "same", &PRICED, &usage(10, 0));
        assert_eq!(record.model_usage.len(), 2);
    }

    #[test]
    fn an_unpriced_response_makes_only_its_models_cost_unknown() {
        let mut record = SessionRecord::new("p", "m", "/w");
        record.book_response("a", "priced", &PRICED, &usage(1_000_000, 0));
        record.book_response("b", "mystery", &ModelPricing::Unknown, &usage(10, 1));
        assert_eq!(record.model_usage[0].cost_usd, Some(3.0));
        assert_eq!(record.model_usage[1].cost_usd, None);
        assert_eq!(record.cost_usd, None);
        // Later responses do not bring a cost back.
        record.book_response("a", "priced", &PRICED, &usage(1_000_000, 0));
        assert_eq!(record.model_usage[0].cost_usd, Some(6.0));
        assert_eq!(record.cost_usd, None);
    }

    #[test]
    fn a_record_saved_before_the_cost_with_usage_stays_unpriced() {
        let mut record = SessionRecord::new("p", "m", "/w");
        record.usage_total = usage(100, 10);
        record.cost_usd = None;
        record.book_response("a", "m", &PRICED, &usage(10, 1));
        assert_eq!(record.cost_usd, None);
        assert_eq!(
            record.model_usage[0].cost_usd,
            Some(PRICED.cost(&usage(10, 1)).unwrap())
        );
    }

    #[test]
    fn model_usage_stays_off_the_file_while_empty() {
        let mut record = SessionRecord::new("p", "m", "/w");
        assert!(
            !serde_json::to_string(&record)
                .unwrap()
                .contains("model_usage")
        );
        record.book_response("a", "m", &PRICED, &usage(1, 1));
        let json = serde_json::to_string(&record).unwrap();
        let back: SessionRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back.model_usage, record.model_usage);
    }
}
