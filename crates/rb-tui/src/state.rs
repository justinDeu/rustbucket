use rb_ipc::{Delivery, ImageInput, MentionPayload, TranscriptMessage};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

pub use rb_client::view::{
    ApprovalRequestView, ApprovalSnapshot, DaemonSnapshot, JobsSnapshot, ModelSnapshot,
    PermissionModeView, PermissionSnapshot, PipelineSnapshot, ProviderSnapshot, RunSnapshot,
    SessionView, SharedContextSnapshot, StreamingSnapshot, StreamingToolUseSnapshot, TeamSnapshot,
    TranscriptSnapshot, UsageSnapshot, WorkspaceRootView,
};

/// What the panels draw: the session as the daemon reported it (`view`),
/// and what only this terminal keeps. It reads and serializes as one
/// state, as the Lua side sees it: the terminal's fields sit where the
/// panels read them (`queued_messages`,
/// `live_output`, `connection`, `git`,
/// `dictation`; `transcript.scroll_pct` is patched into the Lua table per
/// frame instead, see [`TuiSnapshot::set_scroll_pct`]).
#[derive(Clone, Debug, Default)]
pub struct TuiSnapshot {
    pub view: SessionView,
    pub scroll_pct: Option<f32>,
    /// Cards for what waits, shown at the bottom of the transcript: the
    /// messages the daemon holds for a turn, then the commands this terminal
    /// holds back. Populated each frame from the daemon's queue and
    /// `SurfaceState::deferred_commands` before serialization — not
    /// persisted or sent over IPC.
    pub queued_messages: Vec<QueuedMessageView>,
    /// The tails of tool calls that are running now, oldest call first.
    /// Normally one: tool calls run in sequence. Each leaves when its result
    /// lands in the transcript.
    pub live_output: Vec<crate::live_output::LiveOutput>,
    pub observation_live_output: Vec<crate::live_output::LiveOutput>,
    /// The link to the daemon: connected, reconnecting or given up, and
    /// whether the daemon is another build. Segments read it as
    /// `state.connection`.
    pub connection: rb_client::reconnect::LinkView,
    /// Native dictation (speech-to-text) status, surfaced to the statusline
    /// segment as `state.dictation`. Populated each frame in `draw()`.
    pub dictation: crate::dictation::DictationSnapshot,
    /// A local extract while the idle recap is visible.
    pub recap: Option<String>,
}

impl From<SessionView> for TuiSnapshot {
    fn from(view: SessionView) -> Self {
        Self {
            view,
            ..Self::default()
        }
    }
}

impl std::ops::Deref for TuiSnapshot {
    type Target = SessionView;
    fn deref(&self) -> &SessionView {
        &self.view
    }
}

impl std::ops::DerefMut for TuiSnapshot {
    fn deref_mut(&mut self) -> &mut SessionView {
        &mut self.view
    }
}

impl TuiSnapshot {
    /// The transcript on screen: the child's while its view is open, else
    /// the session's.
    pub(crate) fn displayed_transcript(&self) -> &TranscriptSnapshot {
        self.observation
            .as_ref()
            .map(|o| &o.view.transcript)
            .unwrap_or(&self.transcript)
    }

    fn displayed_transcript_mut(&mut self) -> &mut TranscriptSnapshot {
        if let Some(observation) = &mut self.view.observation {
            &mut observation.view.transcript
        } else {
            &mut self.view.transcript
        }
    }

    /// The roster row of the child on screen.
    fn viewed_run(&self) -> Option<&serde_json::Value> {
        let observation = self.observation.as_ref()?;
        self.runs.by_id.get(&observation.child_session_id)
    }

    /// Whether the child on screen runs now, by the roster.
    pub fn viewed_child_running(&self) -> bool {
        self.viewed_run()
            .is_some_and(|run| run["status"] == "running")
    }

    /// The session the input talks to: the child on screen, else the
    /// attached one.
    pub fn input_session_id(&self) -> Option<&str> {
        self.observation
            .as_ref()
            .map(|observation| observation.child_session_id.as_str())
            .or(self.session_id.as_deref())
    }

    /// The session above the child on screen, when that is a child too:
    /// where Esc goes from here. `None` with no child on screen or one the
    /// attached session started.
    pub fn viewed_parent_child(&self) -> Option<String> {
        let observation = self.observation.as_ref()?;
        let parent = self.viewed_run()?["parent_session_id"].as_str()?;
        (parent != observation.parent_session_id && self.runs.by_id.contains_key(parent))
            .then(|| parent.to_string())
    }

    /// What Lua sees of the child view: who it is and whether it runs.
    /// Never the child's own history, which `transcript` shows.
    fn observation_json(
        &self,
        observation: &rb_client::view::ChildObservation,
    ) -> serde_json::Value {
        let alias = self
            .viewed_run()
            .and_then(|run| run["alias"].as_str())
            .unwrap_or_default();
        serde_json::json!({
            "child_id": observation.child_session_id,
            "child_session_id": observation.child_session_id,
            "parent_session_id": observation.parent_session_id,
            "alias": alias,
            "running": self.viewed_child_running(),
            "ended": observation.ended,
            "loading": !observation.initialized && !observation.ended,
        })
    }

    /// Project the selected child into the ordinary status fields. The
    /// attached session keeps ownership of approvals, drafts and transport.
    fn child_status(&self, json: &mut serde_json::Value) {
        let empty = serde_json::Value::Null;
        let row = self.viewed_run().unwrap_or(&empty);
        let full = row["model"].as_str().unwrap_or_default();
        let (provider, model) = full.split_once('/').unwrap_or(("", full));
        let context = row["last_context_tokens"].as_u64().unwrap_or_default();
        let window = row["context_window"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok());
        let last =
            serde_json::from_value::<rb_schema::usage::Usage>(row["last_usage"].clone()).ok();
        let total = serde_json::from_value::<rb_schema::usage::Usage>(row["usage"].clone())
            .unwrap_or_default();
        json["provider"]["current"] = provider.into();
        json["model"]["current"] = model.into();
        json["model"]["provider"] = provider.into();
        json["model"]["reasoning_effort"] = row["reasoning_effort"].clone();
        json["model"]["context_window"] = window.into();
        let status = &mut json["status"];
        status["provider"] = provider.into();
        status["model"] = model.into();
        status["effort"] = row["reasoning_effort"].clone();
        status["context"] =
            serde_json::json!(rb_schema::status::ContextStatus::of(context, window));
        status["last_usage"] =
            serde_json::json!(last.as_ref().map(rb_schema::status::UsageSplit::of));
        status["session_cost"] = row["session_cost"].clone();
        status["breakdown"] = serde_json::Value::Null;
        if self.status.provider != provider {
            status["rate_limits"] = serde_json::Value::Null;
        }
        let last = last.unwrap_or_default();
        json["usage"] = serde_json::json!(UsageSnapshot {
            last_context_tokens: context as u32,
            session_total_tokens: total.total_tokens(),
            last_input_tokens: last.input_tokens,
            last_output_tokens: last.output_tokens,
            last_cache_read_tokens: last.cache_read_tokens.unwrap_or(0),
            last_cache_creation_tokens: last.cache_creation_tokens.unwrap_or(0),
            session_input_tokens: total.input_tokens,
            session_output_tokens: total.output_tokens,
            session_cache_read_tokens: total.cache_read_tokens.unwrap_or(0),
            session_cache_creation_tokens: total.cache_creation_tokens.unwrap_or(0),
        });
    }

    /// The state as the Lua side reads it: the view, with the terminal's
    /// fields put where the panels look for them.
    pub fn to_json(&self) -> serde_json::Result<serde_json::Value> {
        let mut json = serde_json::to_value(&self.view)?;
        // A child's view shows the child's transcript. The approvals stay:
        // a child's ask comes to its top-level session, and the card names
        // the agent that asks.
        if let Some(observation) = &self.observation {
            self.child_status(&mut json);
            json["observation"] = self.observation_json(observation);
            json["transcript"] = serde_json::to_value(self.displayed_transcript())?;
            json["transcript"]["streaming"]["live_output"] =
                serde_json::to_value(&self.observation_live_output)?;
        } else {
            json["transcript"]["streaming"]["live_output"] =
                serde_json::to_value(&self.live_output)?;
        }
        // The cards of what waits, the shown session's (`draw` fills them).
        json["transcript"]["queued_messages"] = serde_json::to_value(&self.queued_messages)?;
        json["daemon"]["connection"] = serde_json::to_value(&self.connection)?;
        json["dictation"] = serde_json::to_value(&self.dictation)?;
        if let Some(text) = &self.recap {
            json["recap"] = serde_json::Value::String(text.clone());
        }
        Ok(json)
    }
}

impl Serialize for TuiSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

/// A [`TuiSnapshot`] paired with a lazily recomputed serialized form.
///
/// The draw path serializes the snapshot to `serde_json::Value` once per frame
/// and converts it into Lua tables for the panel renderers. Serialization walks
/// the entire transcript, so on frames where nothing in the snapshot changed
/// (cursor blink, spinner ticks, resize) re-serializing is pure waste.
///
/// `CachedSnapshot` tracks a dirty bit that *every* mutable borrow flips via
/// `DerefMut`. [`CachedSnapshot::serialized`] recomputes only when dirty and
/// otherwise hands back the cached `Value`. Because any `&mut` access marks the
/// snapshot dirty, the cache can never go stale: the worst case is a redundant
/// re-serialize after a mutable borrow that happened to change nothing. Callers
/// that mutate then want the cache to stay clean should guard with an equality
/// check and only assign when the value actually differs (see `draw()`).
pub struct CachedSnapshot {
    inner: TuiSnapshot,
    dirty: bool,
    cached: Option<serde_json::Value>,
    /// Number of real (re)serializations performed. A cheap always-on
    /// instrumentation counter; also lets tests assert cache hits.
    serialize_count: u64,
    /// Identifies the current serialization across every `CachedSnapshot`:
    /// two equal generations mean equal JSON, so a converted Lua table can be
    /// reused. Replacing the whole snapshot cannot repeat a value.
    generation: u64,
    /// The serialization before the current one, with its generation. Lets a
    /// consumer find what changed instead of converting everything again.
    previous: Option<(u64, serde_json::Value)>,
    /// The transcript messages as of the last serialization. A frame where
    /// something else changed (every streamed chunk, a status change) finds
    /// them equal and keeps their serialized form, so its cost does not grow
    /// with the length of the transcript.
    messages_shadow: Vec<TranscriptMessage>,
    /// How many leading messages the current serialization shares with
    /// `previous`. `previous` has given its serialized messages to the current
    /// one and holds `null` in their place.
    messages_kept: usize,
}

/// What [`CachedSnapshot::previous`] hands back.
pub struct PreviousSerialization<'a> {
    pub generation: u64,
    pub json: &'a serde_json::Value,
    /// How many leading transcript messages equal those of the current
    /// serialization. `json` holds nothing useful for the messages.
    pub messages_kept: usize,
}

static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl CachedSnapshot {
    pub fn new(inner: TuiSnapshot) -> Self {
        Self {
            inner,
            dirty: true,
            cached: None,
            serialize_count: 0,
            generation: 0,
            previous: None,
            messages_shadow: Vec::new(),
            messages_kept: 0,
        }
    }

    /// The generation of the serialization [`serialized`](Self::serialized)
    /// last returned.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Set the transcript scroll position without invalidating the cached
    /// serialization. It is a client-only value: Rust derives it from the
    /// transcript panel's `scroll` report and patches it into the converted
    /// Lua state table every frame (`patch_frame_fields`), where the
    /// statusline reads it. Dirtying the snapshot for it would rebuild the
    /// whole transcript's Lua table on every scroll step.
    pub fn set_scroll_pct(&mut self, scroll_pct: Option<f32>) {
        self.inner.scroll_pct = scroll_pct;
    }

    /// Serialize the snapshot, reusing the cached `Value` when nothing has
    /// mutated the snapshot since the last call.
    pub fn serialized(&mut self) -> &serde_json::Value {
        if self.dirty || self.cached.is_none() {
            let mut old = self.cached.take();
            // The messages are most of the snapshot and change least: history
            // grows at its end. Serialize everything else, keep the serialized
            // form of the leading messages that did not change, and serialize
            // only the ones after them.
            let messages = std::mem::take(&mut self.inner.displayed_transcript_mut().messages);
            // The child replaces the parent transcript in the serialized
            // view. Do not serialize the hidden history on every delta.
            let hidden = self
                .inner
                .observation
                .is_some()
                .then(|| std::mem::take(&mut self.inner.view.transcript));
            let mut fresh = self.inner.to_json().unwrap_or_default();
            if let Some(hidden) = hidden {
                self.inner.view.transcript = hidden;
            }
            self.inner.displayed_transcript_mut().messages = messages;
            let current = &self.inner.displayed_transcript().messages;
            let mut messages_json = match old
                .as_mut()
                .and_then(|json| json.pointer_mut("/transcript/messages"))
                .map(std::mem::take)
            {
                Some(serde_json::Value::Array(items)) => items,
                _ => Vec::new(),
            };
            let kept = self
                .messages_shadow
                .iter()
                .zip(current)
                .take_while(|(was, is)| was == is)
                .count()
                .min(messages_json.len());
            messages_json.truncate(kept);
            messages_json.extend(
                current[kept..]
                    .iter()
                    .map(|message| serde_json::to_value(message).unwrap_or_default()),
            );
            self.messages_shadow.truncate(kept);
            self.messages_shadow.extend_from_slice(&current[kept..]);
            self.messages_kept = kept;
            if let Some(slot) = fresh.pointer_mut("/transcript/messages") {
                *slot = serde_json::Value::Array(messages_json);
            }
            self.previous = old.map(|json| (self.generation, json));
            self.cached = Some(fresh);
            self.serialize_count += 1;
            self.generation = NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.dirty = false;
        }
        self.cached
            .as_ref()
            .expect("cached value populated above when needed")
    }

    /// The serialization [`serialized`](Self::serialized) last produced, if
    /// there is one. Does not refresh a dirty snapshot.
    pub fn json(&self) -> Option<&serde_json::Value> {
        self.cached.as_ref()
    }

    /// The serialization before the current one and its generation.
    pub fn previous(&self) -> Option<PreviousSerialization<'_>> {
        self.previous
            .as_ref()
            .map(|(generation, json)| PreviousSerialization {
                generation: *generation,
                json,
                messages_kept: self.messages_kept,
            })
    }

    /// Whether the next [`serialized`](Self::serialized) call would recompute.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Total number of serializations performed so far.
    pub fn serialize_count(&self) -> u64 {
        self.serialize_count
    }
}

impl Default for CachedSnapshot {
    fn default() -> Self {
        Self::new(TuiSnapshot::default())
    }
}

impl std::fmt::Debug for CachedSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedSnapshot")
            .field("inner", &self.inner)
            .field("dirty", &self.dirty)
            .field("serialize_count", &self.serialize_count)
            .finish()
    }
}

impl std::ops::Deref for CachedSnapshot {
    type Target = TuiSnapshot;
    fn deref(&self) -> &TuiSnapshot {
        &self.inner
    }
}

impl std::ops::DerefMut for CachedSnapshot {
    fn deref_mut(&mut self) -> &mut TuiSnapshot {
        // Any mutable access invalidates the cached serialization.
        self.dirty = true;
        &mut self.inner
    }
}

impl Serialize for CachedSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.inner.serialize(serializer)
    }
}

/// A lightweight view of a queued input for transcript rendering.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessageView {
    /// The head of the queued text: enough to recognise the message by. The
    /// view is rebuilt and drawn every frame, and a queued paste can run to
    /// megabytes.
    pub text: String,
    pub index: usize,
    /// Non-empty lines of the message that `text` leaves out.
    #[serde(default)]
    pub hidden_lines: usize,
    /// A slash command that waits for the turn, not a message.
    #[serde(default)]
    pub command: bool,
    /// How the daemon will deliver a message: `steer`, `queue` or
    /// `interrupt`. Empty for a command, which only this terminal holds.
    #[serde(default)]
    pub delivery: String,
}

impl QueuedMessageView {
    /// Lines of a queued message the card shows before summarising the rest.
    const PREVIEW_LINES: usize = 5;
    /// Characters kept of each of those lines. The card does not wrap, so
    /// nothing past the panel's width shows, and one line can be megabytes.
    const PREVIEW_LINE_CHARS: usize = 200;

    pub fn preview(text: &str, index: usize) -> Self {
        // Blank lines are skipped, as the card has always drawn it.
        let mut lines = text.split('\n').filter(|line| !line.is_empty());
        let shown: Vec<String> = lines
            .by_ref()
            .take(Self::PREVIEW_LINES)
            .map(
                |line| match line.char_indices().nth(Self::PREVIEW_LINE_CHARS) {
                    Some((cut, _)) => format!("{}…", &line[..cut]),
                    None => line.to_string(),
                },
            )
            .collect();
        Self {
            text: shown.join("\n"),
            index,
            hidden_lines: lines.count(),
            command: text.starts_with('/'),
            delivery: String::new(),
        }
    }

    /// The card of a message the daemon holds.
    pub fn of_message(item: &rb_ipc::QueuedInput, index: usize) -> Self {
        let delivery = match item.delivery {
            rb_ipc::Delivery::Steer => "steer",
            rb_ipc::Delivery::Queue => "queue",
            rb_ipc::Delivery::Interrupt => "interrupt",
        };
        Self {
            command: false,
            delivery: delivery.to_string(),
            // A message that starts with a slash is still a message here.
            ..Self::preview(&item.text, index)
        }
    }
}

/// What the words typed on an approval card are for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ApprovalText {
    /// A comment that approves once and reaches the model after the result.
    #[default]
    Comment,
    /// The feedback a plan sent back for more planning carries.
    Plan,
    /// The reason a denial sends the model as the call's result.
    Deny,
}

/// The standing answer the card's always line offers: how broad a grant it
/// makes, and where it holds. `tab` cycles both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApprovalGrantChoice {
    pub breadth: rb_ipc::GrantBreadth,
    pub scope: rb_ipc::ApprovalScope,
}

impl Default for ApprovalGrantChoice {
    fn default() -> Self {
        Self {
            breadth: rb_ipc::GrantBreadth::Exact,
            scope: rb_ipc::ApprovalScope::Project,
        }
    }
}

impl ApprovalGrantChoice {
    /// The next stop of `tab`: the breadth cycles within the grant the call
    /// offers (a pattern grant only; an exact one has no wider breadth to
    /// give; `words` is false when the grant has no subcommand words, so
    /// prefix is skipped), then the scope does, then it starts over.
    pub fn cycled(&self, pattern: bool, words: bool) -> Self {
        use rb_ipc::ApprovalScope as Scope;
        use rb_ipc::GrantBreadth as Breadth;
        let (breadth, wrapped) = match (self.breadth, pattern) {
            (Breadth::Exact, true) if words => (Breadth::Prefix, false),
            (Breadth::Exact, true) => (Breadth::Program, false),
            (Breadth::Prefix, _) => (Breadth::Program, false),
            (Breadth::Exact, false) | (Breadth::Program, _) => (Breadth::Exact, true),
        };
        // The breadth walks its ring; when it wraps to the start, the scope
        // takes its turn, so every tab changes exactly one thing.
        let scope = if wrapped {
            match self.scope {
                Scope::Project => Scope::Session,
                Scope::Session | Scope::Once => Scope::Project,
            }
        } else {
            self.scope
        };
        Self { breadth, scope }
    }
}

/// A message this terminal sent whose admission the daemon has not
/// acknowledged (`InputAdmitted`). Kept so a disconnect in between can
/// neither lose the message nor send it twice: the resend after a
/// reconnect goes out under the same `client_msg_id`, and the daemon
/// admits an id once.
#[derive(Clone, Debug)]
pub struct PendingSubmission {
    pub session_id: String,
    pub client_msg_id: String,
    pub content: String,
    pub mentions: Vec<MentionPayload>,
    pub images: Vec<ImageInput>,
    pub delivery: Delivery,
    /// Original chips and bytes, retained until an admission decision.
    pub attachments: Vec<crate::runtime::Attachment>,
    /// Only a message that armed the current pre-admission spinner can undo it.
    pub tentative_wait: Option<Instant>,
    /// A definite rejection is recoverable only in its original session.
    pub rejected: bool,
}

/// Viewport and cursor saved while an incremental search previews hits.
#[derive(Debug, Clone)]
pub(crate) struct SearchOrigin {
    pub cursor: Option<String>,
    pub offset: Option<u16>,
    pub anchor: Option<SearchAnchor>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SearchAnchor {
    pub id: String,
    pub row: u64,
}

#[derive(Debug, Default)]
pub(crate) struct SearchNavigation {
    pub reverse: bool,
    /// Zero-based block and occurrence within that block for the selected hit.
    pub block_hit: Option<(usize, usize)>,
    /// Ctrl-O while typing a search changes its scope, never the global display.
    pub include_collapsed: bool,
    pub origin: Option<SearchOrigin>,
    /// The panel resolves a target to a rendered row, once it has finished layout.
    pub seek: Option<String>,
    pub restore: Option<SearchAnchor>,
    /// A previous-match request at the oldest loaded hit waits for the next page.
    pub older_pending: bool,
    /// A fold opened by preview, and its prior override if there was one.
    pub preview_fold: Option<(String, Option<bool>)>,
}

#[derive(Debug)]
pub(crate) struct TranscriptSelection {
    pub anchor: ratatui::layout::Position,
    pub end: ratatui::layout::Position,
    pub area: ratatui::layout::Rect,
    pub scroll: Option<(u64, u64, u64)>,
    pub held: bool,
    pub copy: bool,
}

#[derive(Debug)]
pub struct SurfaceState {
    pub(crate) transcript_selection: Option<TranscriptSelection>,
    pub(crate) recap: crate::recap::Recap,
    /// The main session's draft while a child's view is open: the input
    /// belongs to the child then, and the draft comes back on return.
    pub parent_draft: Option<InputState>,
    /// Only lines the user submitted here. A spawned task or a fork's
    /// inherited transcript must not become editable command history.
    pub(crate) child_histories: HashMap<String, InputHistory>,
    pub input: InputState,
    pub focus: Option<String>,
    pub mode: String,
    pub mode_before_approval: Option<String>,
    /// True while the user expanded the card's body to the full preview
    /// (`d` in approval mode). Reset on every batch/mode change.
    pub approval_expanded: bool,
    /// True while the card shows its `?` details rows (rule ids, call id,
    /// the requester). Reset on every batch/mode change.
    pub approval_details: bool,
    /// The words being typed on an approval card: a comment that approves,
    /// the feedback for a plan sent back for more planning, or the reason a
    /// denial sends. `None` outside that step.
    pub approval_feedback: Option<String>,
    /// What the words in `approval_feedback` are for.
    pub approval_text: ApprovalText,
    /// The breadth and scope the always line offers, as `tab` left them.
    /// Reset whenever the front card changes.
    pub approval_grant: ApprovalGrantChoice,
    /// Holds the approval card's keys until the keyboard rests: the batch
    /// may come up while the user types into the input.
    pub approval_quiet: KeyQuiet,
    /// Identity of the card that last drew reviewably (the whole call on
    /// screen): an explicit answer needs it.
    pub approval_reviewable: Option<String>,
    /// The last card on screen is the fallback card (the minimal Rust card
    /// a failing Lua card leaves): its keys are the three it names.
    pub approval_fallback: bool,
    /// The rect the approval card last drew in, for the geometry gate.
    pub approval_rect: ratatui::layout::Rect,
    /// The front card id a replacement of the approval surface last drew
    /// (`show`): the show-on-change, update-on-vm-change rule of a
    /// replaced card. `None` when no card is being driven.
    pub approval_card_shown: Option<String>,
    /// The hash of the vm a replacement last drew: an `update` frame fires
    /// only when what the card shows changed.
    pub approval_card_key: u64,
    /// A replaced card's `card.close(id)`: this one card goes back to the
    /// native one — its `hide` fired, the native card draws it, its keys
    /// answer — until the batch moves on to another card.
    pub approval_card_declined: Option<String>,
    /// The complete parent batch, including cards already answered locally.
    pub parent_approval_ids: Vec<String>,
    /// Decisions held until every parent card has been answered.
    pub staged_approvals: HashMap<String, rb_ipc::ApprovalDecision>,
    pub scroll_offsets: BTreeMap<String, u16>,
    pub panel_state: BTreeMap<String, serde_json::Value>,
    /// Transcript geometry from the last completed, unobscured frame. Cleared
    /// when geometry or folds change so clicks never use a provisional viewport.
    pub transcript_mouse_area: Option<ratatui::layout::Rect>,
    /// Where the last frame painted the "jump to the bottom" hint over the
    /// transcript, when it did. A click inside it resumes following.
    pub transcript_jump_hint: Option<ratatui::layout::Rect>,
    pub modal_stack: Vec<String>,
    pub waiting_since: Option<Instant>,
    /// The transcript panel's last `scroll` report: rows of content, rows of
    /// viewport, and the offset (0 at the live bottom). None when the panel
    /// is not reporting one. Drives the Rust-painted scrollbar.
    pub transcript_scroll: Option<(u64, u64, u64)>,
    /// When the report last changed, for the scrollbar's auto-hide. None
    /// while no report is live.
    pub transcript_scroll_at: Option<Instant>,
    /// The session a `/new` or a resume left attached when an `Error` ended
    /// its wait. Errors carry no request id, so the error may belong to
    /// something else and the real `SessionOpened` still come: it detaches
    /// this session when it does.
    pub abandoned_open: Option<String>,
    pub autocomplete_selected: usize,
    /// The input text the user moved the popup's highlight at with the arrow
    /// keys. While the text is exactly that, Enter accepts the highlighted
    /// entry. Any edit lets Enter run what is typed.
    pub autocomplete_moved_for: Option<String>,
    /// The input text the user closed the completion popup at with Esc. The
    /// popup stays closed while the text is exactly that, so Enter then
    /// sends what is typed. Any edit opens it again.
    pub autocomplete_dismissed: Option<String>,
    /// The autocomplete popup's open revision: bumped on every close to
    /// open move. It is the `v` of every `autocomplete.row` vm and of the
    /// replacement's, so the hooks' cache holds once per distinct item per
    /// open and a reopened popup redraws everything.
    pub autocomplete_rev: u64,
    /// Whether the autocomplete popup drew on the last frame: the open and
    /// close transitions drive the replacement's `show` and `hide`.
    pub autocomplete_open: bool,
    /// Panels currently hidden by the user. Hidden panels are excluded from
    /// layout solving and receive zero space. Toggling restores them.
    pub hidden_panels: BTreeSet<String>,
    /// When in "codeblock" mode, holds the list of code blocks available for
    /// selection and the currently highlighted index.
    pub code_block_selection: Option<CodeBlockSelection>,
    /// Id of the transcript item the navigation cursor is on, in `normal`
    /// mode. `None` means no item is focused (e.g. empty transcript or
    /// insert mode). The id matches an entry in the renderer's item map.
    pub transcript_cursor: Option<String>,
    /// Visibility requested during cooperative loading. Remember the target so
    /// clearing or replacing the cursor cannot replay an obsolete jump.
    pub pending_cursor_visibility: Option<String>,
    /// Per-item fold overrides keyed by fold id (`tool_use_id`, or
    /// `message_id:block_idx` for thinking). Present = explicit user choice
    /// (`true` open, `false` closed); absent = the item type's default.
    /// Supersedes the earlier read_file-only `expanded_results`: transcript
    /// navigation folds any foldable card by this single map.
    pub folds: HashMap<String, bool>,
    /// The thinking display is flipped from its default
    /// (`transcript.thinking_toggle`, `<C-o>`): the default is one line per
    /// block, or full text with `roles.thinking.collapsed = false`. The
    /// transcript panel reads it as `ctx.thinking_flipped`.
    pub thinking_flipped: bool,
    /// Slash commands typed during a turn that cannot run until it ends
    /// (`/compact`, `/new`, a model switch). They are this terminal's:
    /// the daemon queues messages, not commands. The oldest runs when a
    /// turn ends with nothing queued behind it. Shown beside the daemon's
    /// queue.
    pub deferred_commands: Vec<String>,
    /// Queued messages a pull-back asked the daemon to remove and it has not
    /// answered yet, so a second press takes the one before them.
    pub pulling_back: Vec<String>,
    /// Messages sent whose `InputAdmitted` has not arrived. Resent under
    /// their own id after a reconnect; they stay with the session they were
    /// sent to.
    pub pending_submissions: Vec<PendingSubmission>,
    /// Pictures pasted into the input, each under its `[Image #N]` chip.
    /// They go with the message whose text still holds the chip.
    pub attachments: Vec<crate::runtime::Attachment>,
    pub(crate) search_nav: SearchNavigation,
    /// Live query being typed in search mode before Enter commits it.
    pub search_input: String,
    /// Committed query that drives transcript highlighting and `n`/`N` jumps.
    /// Cleared on Esc. Set from `search_input` on Enter.
    pub search_query: Option<String>,
    /// One displayed message index per occurrence, in transcript order.
    /// Repeated indices let navigation visit every hit in a long reply.
    pub search_matches: Vec<usize>,
    /// Cursor into `search_matches` for `n`/`N` navigation. `None` means no
    /// active match selected (e.g. query cleared or no matches).
    pub current_match_idx: Option<usize>,
    /// The `/rewind` and `/fork` pickers, and what waits on their answers.
    pub turns: crate::turns_ui::TurnsUi,
    /// Where the user is on the card of the question in front: the option
    /// or field picked, and what is typed into the form.
    pub question: crate::runtime::QuestionCard,
    /// `/inspect`: the crosshair over the painted screen and the cell report
    /// float. `None` on every ordinary frame, which builds no grid.
    pub inspection: Option<crate::runtime::Inspection>,
}

/// Keeps keys typed for the input from answering a card that comes up under
/// them. The card takes a key only after the keyboard rested for
/// [`KeyQuiet::GAP`]: a key before that is dropped and starts the rest over,
/// since the user is still typing what was meant for the input.
#[derive(Clone, Copy, Debug)]
pub struct KeyQuiet {
    until: Option<Instant>,
    gap: Duration,
}

impl Default for KeyQuiet {
    fn default() -> Self {
        Self {
            until: None,
            gap: Self::GAP,
        }
    }
}

impl KeyQuiet {
    /// How long the keyboard rests before a new card takes a key, unless
    /// `rb.opt.ui.timing.approval_quiet_ms` says otherwise.
    pub const GAP: Duration = Duration::from_millis(400);

    /// The guard of a card that came up at `now`, with the default rest.
    pub fn from(now: Instant) -> Self {
        Self::with_gap(now, Self::GAP)
    }

    /// The guard of a card that came up at `now`, with `gap` of rest.
    pub fn with_gap(now: Instant, gap: Duration) -> Self {
        Self {
            until: Some(now + gap),
            gap,
        }
    }

    /// Whether a key pressed at `now` reaches the card.
    pub fn admit(&mut self, now: Instant) -> bool {
        match self.until {
            Some(until) if now < until => {
                self.until = Some(now + self.gap);
                false
            }
            _ => {
                self.until = None;
                true
            }
        }
    }
}

/// State for the code-block copy mode.
#[derive(Clone, Debug)]
pub struct CodeBlockSelection {
    /// The code blocks extracted from the last assistant message.
    pub blocks: Vec<(String, String)>,
    /// Currently highlighted index.
    pub highlight_index: usize,
}

#[derive(Clone, Debug, Default)]
pub struct InputState {
    /// Navigation and the recalled draft belong to this editor. Opening a
    /// child sets them aside with the main session's text and cursor.
    pub history: InputHistory,
    pub text: String,
    pub cursor: usize,
    /// A selection in the input, as ordered byte offsets `start..stop`
    /// (`start == stop` never happens: no selection is `None`). The input
    /// panel highlights it; `rb.ui.input.select` sets it.
    pub selection: Option<(usize, usize)>,
}

/// Maximum number of entries retained in input history.
const INPUT_HISTORY_CAP: usize = 1000;

/// Per-session input history. Stores submitted user messages and supports
/// Up/Down navigation through them. Position == entries.len() means "at the
/// draft" (active editing, not navigating history).
#[derive(Clone, Debug, Default)]
pub struct InputHistory {
    entries: Vec<String>,
    /// Navigation index. `entries.len()` means the active draft.
    position: usize,
    /// The in-progress text saved when the user first presses Up.
    draft: String,
}

impl InputHistory {
    /// Record a submitted message. Resets navigation to the draft position.
    pub fn push(&mut self, entry: String) {
        // Skip duplicates (re-submitting the same text consecutively).
        if self.entries.last().is_some_and(|e| e == &entry) {
            self.reset_nav();
            return;
        }
        if self.entries.len() >= INPUT_HISTORY_CAP {
            self.entries.remove(0);
        }
        self.entries.push(entry);
        self.reset_nav();
    }

    /// Move to an older entry. Returns the entry text, or `None` if already at
    /// the oldest.
    pub fn navigate_older(&mut self, current_text: &str) -> Option<&str> {
        if self.entries.is_empty() {
            return None;
        }
        if self.position == self.entries.len() {
            // Leaving the draft — save it.
            self.draft = current_text.to_string();
        }
        if self.position == 0 {
            return None;
        }
        self.position -= 1;
        Some(&self.entries[self.position])
    }

    /// Move to a newer entry. Returns `Some(text)` for a history entry, or
    /// `None` when returning to the draft.
    pub fn navigate_newer(&mut self) -> Option<&str> {
        if self.position >= self.entries.len() {
            return None;
        }
        self.position += 1;
        if self.position == self.entries.len() {
            None // back at the draft
        } else {
            Some(&self.entries[self.position])
        }
    }

    /// Restore the saved draft text. Returns the draft.
    pub fn draft(&self) -> &str {
        &self.draft
    }

    /// Whether we are currently navigating history (not at the draft position).
    pub fn is_navigating(&self) -> bool {
        self.position < self.entries.len()
    }

    /// Leave the editor empty on the next visit, with its submitted lines
    /// still available to Up.
    pub(crate) fn take_submitted(&mut self) -> Option<Self> {
        if self.entries.is_empty() {
            return None;
        }
        self.reset_nav();
        Some(std::mem::take(self))
    }

    /// Reset navigation to the draft position without clearing entries.
    fn reset_nav(&mut self) {
        self.position = self.entries.len();
        self.draft.clear();
    }

    /// Put the prompts of `messages` in front of the entries: they come
    /// before every message the history holds, a page of earlier messages
    /// the client loaded. Navigation stays on the entry it was on.
    pub fn prepend_from_transcript(&mut self, messages: &[rb_ipc::TranscriptMessage]) {
        let mut older = InputHistory::default();
        older.load_from_transcript(messages);
        let mut older = older.entries;
        if older.last().is_some() && older.last() == self.entries.first() {
            older.pop();
        }
        let room = INPUT_HISTORY_CAP.saturating_sub(self.entries.len());
        let skip = older.len().saturating_sub(room);
        let added = older.len() - skip;
        self.entries.splice(0..0, older.into_iter().skip(skip));
        self.position += added;
    }

    /// Seed history from transcript messages (used on resume).
    pub fn load_from_transcript(&mut self, messages: &[rb_ipc::TranscriptMessage]) {
        use rb_ipc::{ContentBlock, Role};

        for msg in messages {
            if msg.role != Role::User {
                continue;
            }
            // Collect text blocks for this user message.
            let text: String = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                continue;
            }
            // Avoid duplicates from consecutive messages.
            if self.entries.last().is_some_and(|e| e == &trimmed) {
                continue;
            }
            if self.entries.len() < INPUT_HISTORY_CAP {
                self.entries.push(trimmed);
            }
        }
        self.reset_nav();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_status_fields_follow_the_selected_child_then_restore_the_parent() {
        let mut snap = TuiSnapshot::from(SessionView {
            session_id: Some("parent".into()),
            ..Default::default()
        });
        snap.status.model = "lead".into();
        snap.usage.last_context_tokens = 90;
        snap.runs.by_id.insert(
            "c".into(),
            serde_json::json!({
                "model":"remote/vendor/model", "reasoning_effort":"high",
                "context_window":200, "last_context_tokens":50,
                "usage":{"input_tokens":400,"output_tokens":20},
                "last_usage":{"input_tokens":45,"output_tokens":5},
            }),
        );
        snap.begin_observation("watch".into(), "c".into());
        let state = snap.to_json().unwrap();
        assert_eq!(state["model"]["current"], "vendor/model");
        assert_eq!(state["provider"]["current"], "remote");
        assert_eq!(state["model"]["reasoning_effort"], "high");
        assert_eq!(state["status"]["effort"], "high");
        assert_eq!(state["status"]["context"]["percent"], 25);
        assert_eq!(state["usage"]["last_context_tokens"], 50);
        assert_eq!(state["usage"]["session_total_tokens"], 420);
        snap.observation = None;
        assert_eq!(snap.to_json().unwrap()["status"]["model"], "lead");
        assert_eq!(snap.usage.last_context_tokens, 90);
    }

    #[test]
    fn a_default_snapshot_has_no_session_and_no_daemon_link() {
        let snap = TuiSnapshot::default();
        assert!(snap.session_id.is_none());
        assert!(!snap.daemon.connected);
    }

    // -----------------------------------------------------------------------
    // QueuedMessageView tests
    // -----------------------------------------------------------------------

    #[test]
    fn queued_preview_keeps_a_short_message_whole() {
        let view = QueuedMessageView::preview("fix the bug\nand the test", 2);
        assert_eq!(view.text, "fix the bug\nand the test");
        assert_eq!(view.index, 2);
        assert_eq!(view.hidden_lines, 0);
    }

    #[test]
    fn queued_preview_shows_the_head_of_a_long_message() {
        let text = (1..=40)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let view = QueuedMessageView::preview(&text, 0);
        assert_eq!(view.text, "line 1\nline 2\nline 3\nline 4\nline 5");
        assert_eq!(view.hidden_lines, 35);
    }

    #[test]
    fn queued_preview_skips_blank_lines_and_does_not_count_them() {
        let view = QueuedMessageView::preview("\n\none\n\ntwo\n", 0);
        assert_eq!(view.text, "one\ntwo");
        assert_eq!(view.hidden_lines, 0);
    }

    #[test]
    fn queued_preview_cuts_an_enormous_line_on_a_character_boundary() {
        // One megabyte on a single line, all multi-byte characters.
        let text = "é".repeat(500_000);
        let view = QueuedMessageView::preview(&text, 0);
        assert_eq!(
            view.text.chars().count(),
            201,
            "200 characters and an ellipsis"
        );
        assert!(view.text.ends_with('…'));
        assert_eq!(view.hidden_lines, 0);
    }

    // -----------------------------------------------------------------------
    // CachedSnapshot tests
    // -----------------------------------------------------------------------

    fn large_snapshot(message_count: usize) -> TuiSnapshot {
        use rb_ipc::{ContentBlock, Role, TranscriptMessage};
        let mut snap = TuiSnapshot::default();
        snap.transcript.messages = (0..message_count)
            .map(|i| TranscriptMessage {
                id: format!("m-{i}"),
                role: if i % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                },
                content: vec![ContentBlock::Text {
                    text: format!("message body number {i} with some filler text to serialize"),
                }],
                created_at: i as u64,
            })
            .collect();
        snap
    }

    fn assert_matches_a_plain_serialization(cached: &mut CachedSnapshot, what: &str) {
        let got = cached.serialized().clone();
        let want = serde_json::to_value(&cached.inner).unwrap();
        assert_eq!(
            got, want,
            "{what}: the cached JSON differs from a plain one"
        );
    }

    #[test]
    fn messages_are_serialized_again_only_when_they_change() {
        use rb_ipc::{ContentBlock, TranscriptMessage};
        let mut cached = CachedSnapshot::new(large_snapshot(50));
        assert_matches_a_plain_serialization(&mut cached, "first");
        assert!(cached.previous().is_none());

        // A streamed chunk and a status change leave the messages alone.
        cached.transcript.streaming.text.push_str("hel");
        cached.daemon.status = "streaming".into();
        assert_matches_a_plain_serialization(&mut cached, "streamed chunk");
        let count = cached.transcript.messages.len();
        let previous = cached.previous().expect("a previous serialization");
        assert_eq!(previous.messages_kept, count);

        cached.transcript.streaming.text.push_str("lo");
        assert_matches_a_plain_serialization(&mut cached, "second chunk");
        assert_eq!(cached.previous().unwrap().messages_kept, count);

        // A new message, an edit in place, a replaced content block.
        cached
            .transcript
            .messages
            .push(TranscriptMessage::assistant_text("added"));
        assert_matches_a_plain_serialization(&mut cached, "pushed message");
        assert_eq!(cached.previous().unwrap().messages_kept, count);

        cached.transcript.messages[3].content = vec![ContentBlock::Text {
            text: "edited in place".into(),
        }];
        assert_matches_a_plain_serialization(&mut cached, "edited message");
        assert_eq!(cached.previous().unwrap().messages_kept, 3);

        cached.transcript.messages[3].id = "renamed".into();
        assert_matches_a_plain_serialization(&mut cached, "renamed message");
        assert_eq!(cached.previous().unwrap().messages_kept, 3);

        // Back to a change elsewhere: the edited messages are the new baseline.
        cached.daemon.status = "ready".into();
        assert_matches_a_plain_serialization(&mut cached, "status after edits");
        assert_eq!(cached.previous().unwrap().messages_kept, count + 1);

        cached.transcript.messages.clear();
        assert_matches_a_plain_serialization(&mut cached, "cleared messages");
        assert_eq!(cached.previous().unwrap().messages_kept, 0);
        cached.transcript.messages = large_snapshot(5).view.transcript.messages;
        assert_matches_a_plain_serialization(&mut cached, "replaced messages");
    }

    #[test]
    fn scroll_position_does_not_invalidate_the_serialization() {
        let mut cached = CachedSnapshot::default();
        cached.serialized();
        let generation = cached.generation();
        cached.set_scroll_pct(Some(0.25));
        assert!(
            !cached.is_dirty(),
            "a scroll step must not rebuild the snapshot"
        );
        cached.serialized();
        assert_eq!(cached.generation(), generation);
        assert_eq!(cached.scroll_pct, Some(0.25));
    }

    #[test]
    fn generations_are_unique_across_snapshots() {
        let mut a = CachedSnapshot::default();
        let mut b = CachedSnapshot::default();
        a.serialized();
        b.serialized();
        assert_ne!(a.generation(), b.generation());
        let first = a.generation();
        a.session_id = Some("x".into());
        a.serialized();
        assert_ne!(a.generation(), first);
    }

    #[test]
    fn cached_snapshot_reuses_serialization_until_mutated() {
        let mut cached = CachedSnapshot::new(large_snapshot(500));
        // Fresh cache is dirty until first serialize.
        assert!(cached.is_dirty());
        assert_eq!(cached.serialize_count(), 0);

        let first = cached.serialized().clone();
        assert!(!cached.is_dirty());
        assert_eq!(cached.serialize_count(), 1);

        // Second call with no mutation is a cache hit: no re-serialization.
        let second = cached.serialized().clone();
        assert_eq!(
            cached.serialize_count(),
            1,
            "second serialize must be skipped"
        );
        assert_eq!(first, second);

        // A read-only borrow must not dirty the cache.
        let _ = cached.transcript.messages.len();
        let _ = cached.serialized();
        assert_eq!(
            cached.serialize_count(),
            1,
            "reads must not invalidate cache"
        );

        // Any mutable borrow marks it dirty, forcing a recompute. The scroll
        // share is no longer one of them: Rust patches it into the Lua table
        // per frame, so a scroll step is not in the JSON at all.
        cached.session_id = Some("s".into());
        assert!(cached.is_dirty());
        let third = cached.serialized().clone();
        assert_eq!(
            cached.serialize_count(),
            2,
            "mutation must force re-serialize"
        );
        assert_ne!(second, third);
        assert!(
            third["transcript"].get("scroll_pct").is_none(),
            "the scroll share is patched into the Lua table, not serialized"
        );
    }

    #[test]
    fn cached_snapshot_serialize_matches_direct() {
        let mut cached = CachedSnapshot::new(large_snapshot(32));
        let direct = serde_json::to_value(large_snapshot(32)).unwrap();
        assert_eq!(cached.serialized(), &direct);
    }

    // -----------------------------------------------------------------------
    // InputHistory tests
    // -----------------------------------------------------------------------

    #[test]
    fn history_push_and_navigate() {
        let mut h = InputHistory::default();
        h.push("first".into());
        h.push("second".into());
        h.push("third".into());

        // At draft position initially.
        assert!(!h.is_navigating());

        // Navigate older from empty draft.
        assert_eq!(h.navigate_older("").unwrap(), "third");
        assert!(h.is_navigating());

        assert_eq!(h.navigate_older("").unwrap(), "second");
        assert_eq!(h.navigate_older("").unwrap(), "first");

        // Already at oldest.
        assert!(h.navigate_older("").is_none());
        assert_eq!(h.position, 0);
    }

    #[test]
    fn history_navigate_newer_returns_to_draft() {
        let mut h = InputHistory::default();
        h.push("first".into());
        h.push("second".into());

        // Navigate to oldest.
        h.navigate_older("").unwrap();
        h.navigate_older("").unwrap(); // at "first"

        // Navigate forward.
        assert_eq!(h.navigate_newer().unwrap(), "second");

        // Back at draft.
        assert!(h.navigate_newer().is_none());
        assert!(!h.is_navigating());
    }

    #[test]
    fn history_draft_is_saved_and_restored() {
        let mut h = InputHistory::default();
        h.push("old".into());

        // User has typed a partial message.
        h.navigate_older("partial work").unwrap();
        assert_eq!(h.draft(), "partial work");

        // Navigate back to draft.
        let was_navigating = h.is_navigating();
        assert!(h.navigate_newer().is_none());
        assert!(was_navigating);
        assert_eq!(h.draft(), "partial work");
    }

    #[test]
    fn history_push_resets_navigation() {
        let mut h = InputHistory::default();
        h.push("first".into());
        h.navigate_older("").unwrap();
        assert!(h.is_navigating());

        h.push("second".into());
        assert!(!h.is_navigating());
    }

    #[test]
    fn history_skips_consecutive_duplicates() {
        let mut h = InputHistory::default();
        h.push("same".into());
        h.push("same".into());
        assert_eq!(h.entries.len(), 1);
    }

    #[test]
    fn history_empty_navigate_is_none() {
        let mut h = InputHistory::default();
        assert!(h.navigate_older("").is_none());
        assert!(h.navigate_newer().is_none());
    }

    #[test]
    fn history_single_entry_navigate_cycle() {
        let mut h = InputHistory::default();
        h.push("only".into());

        assert_eq!(h.navigate_older("draft").unwrap(), "only");

        // Can't go older.
        assert!(h.navigate_older("").is_none());

        // Go back to draft.
        let was_navigating = h.is_navigating();
        assert!(h.navigate_newer().is_none());
        assert!(was_navigating);
        assert_eq!(h.draft(), "draft");
    }

    #[test]
    fn history_load_from_transcript_seeds_entries() {
        use rb_ipc::{ContentBlock, Role, TranscriptMessage};

        let messages = vec![
            TranscriptMessage {
                id: "1".into(),
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "hello".into(),
                }],
                created_at: 0,
            },
            TranscriptMessage {
                id: "2".into(),
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "hi there".into(),
                }],
                created_at: 0,
            },
            TranscriptMessage {
                id: "3".into(),
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "how are you".into(),
                }],
                created_at: 0,
            },
        ];

        let mut h = InputHistory::default();
        h.load_from_transcript(&messages);

        assert_eq!(h.entries.len(), 2);
        assert_eq!(h.entries[0], "hello");
        assert_eq!(h.entries[1], "how are you");
        assert!(!h.is_navigating());
    }

    #[test]
    fn history_load_from_transcript_skips_empty() {
        use rb_ipc::{ContentBlock, Role, TranscriptMessage};

        let messages = vec![TranscriptMessage {
            id: "1".into(),
            role: Role::User,
            content: vec![ContentBlock::Text { text: "   ".into() }],
            created_at: 0,
        }];

        let mut h = InputHistory::default();
        h.load_from_transcript(&messages);
        assert!(h.entries.is_empty());
    }
}

#[cfg(test)]
mod key_quiet_tests {
    use super::*;

    #[test]
    fn the_gap_is_the_one_the_guard_was_made_with() {
        let now = Instant::now();
        let mut quiet = KeyQuiet::with_gap(now, Duration::from_millis(1_000));
        // A key inside the gap is dropped and starts the rest over by the same gap.
        assert!(!quiet.admit(now + Duration::from_millis(900)));
        assert!(!quiet.admit(now + Duration::from_millis(1_800)));
        assert!(quiet.admit(now + Duration::from_millis(2_900)));
        assert!(KeyQuiet::default().admit(now));
        assert!(!KeyQuiet::from(now).admit(now + Duration::from_millis(399)));
        assert!(KeyQuiet::from(now).admit(now + Duration::from_millis(401)));
    }
}
