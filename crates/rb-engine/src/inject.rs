//! The injection seam on the engine side: each session's queue of notes,
//! waking an idle session for them, the `Inject` request, the session's
//! `rb.opt.inject` settings, and the notes the harness itself produces.

use crate::Engine;
use crate::TurnRunner;
use crate::TurnWork;
use anyhow::Result;
use anyhow::anyhow;
use rb_agent::hooks::Hooks;
use rb_agent::inject::{Claim, InjectQueue, valid_name};
use rb_agent::session::store::SessionStore;
use rb_ipc::ServerEvent;
use rb_schema::hook::{Framing, HookEvent, InjectCtx, InjectReason, Note, NoteSpec, OnCompact};
use rb_schema::session::RootAccess;
use rb_schema::transcript::ContentBlock;
use rb_schema::transcript::Role;
use rb_schema::transcript::TranscriptMessage;
use rb_tools::jobs::JobManager;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub use rb_script::config::inject::{DEFAULT_MAX_WAKES_PER_HOUR, InjectConfig};

/// Every session's queue of notes and its record of wakes.
#[derive(Default)]
pub(crate) struct Injects {
    queues: std::sync::Mutex<HashMap<String, InjectQueue>>,
    /// When each session was last woken, newest last, within the hour.
    wakes: std::sync::Mutex<HashMap<String, VecDeque<Instant>>>,
    /// Sessions told they are over the wake cap, so it is said once.
    over_cap: std::sync::Mutex<HashSet<String>>,
    /// Sessions loaded from disk that have not run a turn since.
    resumed: std::sync::Mutex<HashSet<String>>,
    /// What a test fixed in place of the machine's date and the catalog's
    /// model capabilities.
    fixed: std::sync::Mutex<FixedFacts>,
}

/// Facts a test may fix. Production never sets them.
#[derive(Default)]
struct FixedFacts {
    date: Option<String>,
    caps: Option<rb_providers::ModelCaps>,
}

impl Injects {
    /// [`InjectQueue::settle_claims`] for every session.
    pub(crate) fn settle_claims(&self) {
        for queue in self
            .queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            queue.settle_claims();
        }
    }

    pub(crate) fn flush_durable(&self) -> std::io::Result<()> {
        for queue in self
            .queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            queue.flush_durable()?;
        }
        Ok(())
    }
    /// The queue of `session_id`, made the first time it is asked for.
    pub(crate) fn queue(&self, session_id: &str) -> InjectQueue {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_string())
            .or_default()
            .clone()
    }

    /// What a test fixed.
    fn fixed(&self) -> FixedFacts {
        let fixed = self.fixed.lock().unwrap_or_else(|e| e.into_inner());
        FixedFacts {
            date: fixed.date.clone(),
            caps: fixed.caps,
        }
    }

    /// Note that `session_id` was loaded from disk: its next turn's notes
    /// are collected as a resume.
    pub(crate) fn mark_resumed(&self, session_id: &str) {
        self.resumed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string());
    }

    /// Whether the session was loaded from disk and has run no turn since.
    /// Asking counts as the turn.
    fn take_resumed(&self, session_id: &str) -> bool {
        self.resumed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
    }

    /// Drop what is queued for a session that closed.
    pub(crate) fn forget(&self, session_id: &str) {
        self.take_resumed(session_id);
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        self.wakes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    /// Count a wake of `session_id` against `per_hour`. False when the
    /// session is over it: the wake does not happen.
    pub(crate) fn admit_wake(&self, session_id: &str, per_hour: u32, now: Instant) -> bool {
        let mut wakes = self.wakes.lock().unwrap_or_else(|e| e.into_inner());
        let log = wakes.entry(session_id.to_string()).or_default();
        while log
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(3600))
        {
            log.pop_front();
        }
        let mut over_cap = self.over_cap.lock().unwrap_or_else(|e| e.into_inner());
        if log.len() >= per_hour as usize {
            if over_cap.insert(session_id.to_string()) {
                tracing::warn!(
                    session_id,
                    per_hour,
                    "the session was woken {per_hour} times in the last hour: its notes wait \
                     for the next user turn"
                );
            }
            return false;
        }
        over_cap.remove(session_id);
        log.push_back(now);
        true
    }
}

/// Who sends an `Inject` request, as the daemon knows it.
#[derive(Clone, Debug)]
pub struct InjectSender {
    /// The name the client gave in `Hello`.
    pub client: String,
    /// The client owns the session's input.
    pub owner: bool,
}

impl Engine {
    /// The session's queue of notes.
    pub fn inject_queue(&self, session_id: &str) -> InjectQueue {
        self.injects.queue(session_id)
    }

    /// The `inject` settings a session starts from, before its
    /// `rb.opt.inject`.
    pub(crate) fn inject_config(&self) -> InjectConfig {
        InjectConfig::default()
    }

    pub(crate) async fn session_inject_config(&self, session_id: &str) -> InjectConfig {
        let fallback = self.inject_config();
        match self.get_runtime(session_id).await {
            Some(runtime) => runtime.host.configured_inject(fallback),
            None => fallback,
        }
    }

    /// What a turn of `session_id` on `provider`/`model` delivers notes
    /// with.
    pub(crate) fn inject_options(
        &self,
        host: &crate::script::LuaHost,
        session_id: &str,
        provider: &str,
        model: &str,
    ) -> rb_agent::turn::InjectOptions {
        self.spawns.restore_messages(self, session_id, false, None);
        let fixed = self.injects.fixed();
        rb_agent::turn::InjectOptions {
            queue: Some(self.inject_queue(session_id)),
            settings: host.configured_inject(self.inject_config()).settings,
            provider: provider.to_string(),
            caps: fixed
                .caps
                .or_else(|| self.model_catalog().model_caps(provider, model)),
            resumed: self.injects.take_resumed(session_id),
            steer: None,
            date: fixed.date,
        }
    }

    /// Test-only: tell `context.inject` hooks of every turn this date,
    /// `YYYY-MM-DD`, in place of the machine's.
    #[doc(hidden)]
    pub fn set_date_for_test(&self, date: &str) {
        self.injects
            .fixed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .date = Some(date.to_string());
    }

    /// Test-only: render notes as a model with these capabilities takes
    /// them, whatever model the session runs.
    #[doc(hidden)]
    pub fn set_model_caps_for_test(&self, caps: rb_providers::ModelCaps) {
        self.injects
            .fixed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .caps = Some(caps);
    }

    /// Queue a note of the harness for `session_id`, once per key. With
    /// `wake`, an idle session starts a turn for it. `claim` decides at
    /// delivery whether it still goes out.
    pub(crate) async fn queue_core_note(
        self: Arc<Self>,
        session_id: String,
        spec: NoteSpec,
        wake: bool,
        claim: Option<Claim>,
    ) {
        let queued = self
            .inject_queue(&session_id)
            .push_once(Note::core(spec), wake, claim);
        if queued && wake {
            // A turn blocked in `wait` ends for it and takes the note with
            // its next request. An idle session is woken below.
            self.attention
                .fire(&session_id, crate::attention::WaitEvent::Notice);
            self.try_drain_wakes(&session_id).await;
        }
    }

    /// Queue a note a command of a script asked for, as the owner that
    /// registered the command (`user`, `project`, `plugin:<name>`), for the
    /// session's next request. `Err` says why the note was refused.
    pub(crate) fn queue_script_note(
        &self,
        session_id: &str,
        source: &str,
        spec: NoteSpec,
    ) -> Result<()> {
        let note = Note::from_source(source, spec);
        rb_agent::inject::validate(&note, &[]).map_err(|e| anyhow!(e))?;
        self.inject_queue(session_id).push(note, false);
        Ok(())
    }

    /// Answer an `Inject` request: check it, queue the note, and wake the
    /// session when asked and allowed. `Err` says why it was refused.
    pub async fn inject(
        self: &Arc<Self>,
        session_id: &str,
        sender: &InjectSender,
        mut note: NoteSpec,
        wake: bool,
        framing: Framing,
    ) -> Result<()> {
        let _operation = self.admit_operation()?;
        if self.get_session(session_id).await.is_none() {
            return Err(anyhow!("no live session: {session_id}"));
        }
        if framing == Framing::User {
            return self.inject_user_text(session_id, sender, note, wake).await;
        }
        if !valid_name(&note.key) {
            return Err(anyhow!(
                "the note key {:?} is not [a-z0-9_.-]{{1,64}}",
                note.key
            ));
        }
        if let Some(kind) = &note.kind
            && !valid_name(kind)
        {
            return Err(anyhow!("the note kind {kind:?} is not [a-z0-9_.-]{{1,64}}"));
        }
        if note.text.trim().is_empty() {
            return Err(anyhow!("the note has no text"));
        }
        if note.attach.is_some() {
            return Err(anyhow!(
                "a client's note cannot concern a tool call: leave out `attach`"
            ));
        }
        let config = self.session_inject_config(session_id).await;
        if wake && !sender.owner && !config.wake_clients.contains(&sender.client) {
            return Err(anyhow!(
                "client {:?} may not wake session {session_id}: it does not own the session \
                 and is not in inject.wake_clients",
                sender.client
            ));
        }
        // Text from a client that does not hold the session is not the
        // user's: it is scanned for instruction-shaped text and marked.
        note.untrusted |= !sender.owner;
        let source = format!("client:{}", client_name(&sender.client));
        self.inject_queue(session_id)
            .push(Note::from_source(&source, note), wake);
        if wake {
            self.attention
                .fire(session_id, crate::attention::WaitEvent::Notice);
            self.clone().spawn_wake_drain(session_id.to_string());
        }
        Ok(())
    }

    /// `Inject` with `framing: user`: the owner's own words. With `wake` and
    /// an idle session the text starts a turn, as a message typed in the
    /// client would, superseding a pending approval as typed text does.
    /// Without it the text is stored as a user message the next turn
    /// carries. That is refused while a tool approval waits: the open calls
    /// must be answered before anything follows them. Text sent while a turn
    /// runs joins the turn as a steer (`SubmitInput`).
    async fn inject_user_text(
        self: &Arc<Self>,
        session_id: &str,
        sender: &InjectSender,
        note: NoteSpec,
        wake: bool,
    ) -> Result<()> {
        if !sender.owner {
            return Err(anyhow!(
                "only the client that owns session {session_id} may send text as the user"
            ));
        }
        if note.text.trim().is_empty() {
            return Err(anyhow!("the text is empty"));
        }
        let runner = TurnRunner::new(self.clone());
        let Some(slot) = runner.claim(session_id).await else {
            let submission = crate::turns::Submission {
                content: note.text,
                mentions: Vec::new(),
                images: Vec::new(),
                delivery: rb_ipc::Delivery::Steer,
                client_msg_id: String::new(),
            };
            return self
                .submit_input(session_id, &sender.client, submission)
                .await
                .map(|_| ());
        };
        let owner_text = note.text.clone();
        let content = vec![ContentBlock::Text { text: note.text }];
        if wake {
            let bus = self
                .get_bus(session_id)
                .await
                .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
            let app = self.clone();
            let session_id = session_id.to_string();
            tokio::spawn(async move {
                TurnRunner::new(app)
                    .run(
                        session_id,
                        bus,
                        slot,
                        TurnWork::OwnerMessage {
                            blocks: content,
                            text: owner_text,
                        },
                    )
                    .await;
            });
            return Ok(());
        }
        // Checked with the turn slot held, so no turn can leave an approval
        // behind in between.
        let stored = if self.session_awaiting_approval(session_id).await {
            Err(anyhow!(
                "session {session_id} waits on a tool approval: answer it first, or send the \
                 text with a wake"
            ))
        } else {
            self.append_user_message(session_id, content, owner_text)
                .await
        };
        // Freed with what waits for the session scheduled: a wake or a
        // message that came while the text was stored starts now.
        slot.release();
        stored
    }

    /// Store a user message that no turn answers yet, and announce it.
    async fn append_user_message(
        &self,
        session_id: &str,
        content: Vec<ContentBlock>,
        owner_text: String,
    ) -> Result<()> {
        let session = self
            .get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let mut sess = session.lock().await;
        let message = TranscriptMessage::new(Role::User, content);
        sess.owner_inputs.push(rb_schema::session::OwnerInput {
            message_id: message.id.clone(),
            text: owner_text,
        });
        sess.messages.push(message.clone());
        sess.touch();
        self.log.save(&sess).await?;
        if let Some(bus) = self.get_bus(session_id).await {
            bus.send(ServerEvent::MessageAdded { message });
        }
        Ok(())
    }

    /// Start a turn for the notes queued for `session_id`, when one of them
    /// asked to wake it and the session is idle. A running turn takes them
    /// with its next request instead, and whoever frees the turn slot calls
    /// this again. Public so the daemon can trigger a drain.
    pub async fn try_drain_wakes(self: Arc<Self>, session_id: &str) {
        let Ok(operation) = self.admit_start() else {
            self.clone().spawn_wake_drain(session_id.to_string());
            return;
        };
        // Never start a turn while the session waits for a tool approval:
        // the calls are not answered yet. The approval continuation drains
        // when it ends.
        if self.session_awaiting_approval(session_id).await {
            return;
        }
        let queue = self.inject_queue(session_id);
        if !queue.wants_wake() {
            return;
        }
        let Some(bus) = self.get_bus(session_id).await else {
            return;
        };
        let per_hour = self
            .session_inject_config(session_id)
            .await
            .max_wakes_per_hour;
        let slot = {
            let mut slots = self.turn_slots.lock();
            if slots.token(session_id).is_some() {
                return;
            }
            // Settle the claims now: a job whose end the model already heard
            // of is no reason for a turn, and uses up no wake.
            let notes = queue.take();
            if notes.is_empty() {
                return;
            }
            queue.restore(notes);
            if !self
                .injects
                .admit_wake(session_id, per_hour, Instant::now())
            {
                return;
            }
            let Some(slot) = slots.claim(
                &self,
                session_id,
                crate::turns::SlotKind::Turn,
                CancellationToken::new(),
                Some(operation),
            ) else {
                return;
            };
            slot
        };
        TurnRunner::new(self.clone())
            .run(session_id.to_string(), bus, slot, TurnWork::Wake)
            .await;
    }

    /// True when the session has an outstanding tool-approval request. Used
    /// to hold wakes and `TurnReady` until the approval resolves (the
    /// pending `tool_use` blocks must be answered before anything else is
    /// appended).
    pub(crate) async fn session_awaiting_approval(&self, session_id: &str) -> bool {
        self.pending_approvals
            .lock()
            .await
            .values()
            .any(|pending| pending.session_id == session_id)
    }

    /// Fire-and-forget: drain any wakes queued for `session_id`. A turn calls
    /// this after freeing its slot so a wake that arrived while it was in
    /// flight runs next.
    pub fn spawn_wake_drain(self: Arc<Self>, session_id: String) {
        // The task holds no strong handle until it drains: an engine its
        // owner dropped, or one parked behind a swap's fence, is not kept
        // alive for it, nor the session locks its store holds.
        let engine = crate::engine_ref::WeakEngine::new(&self);
        let lifecycle = self.lifecycle.clone();
        drop(self);
        tokio::spawn(async move {
            lifecycle.wait_open().await;
            let Some(engine) = engine.upgrade() else {
                return;
            };
            engine.try_drain_wakes(&session_id).await;
        });
    }

    /// The harness's own `context.inject` producer for the engine's
    /// sessions.
    pub(crate) fn core_notes(&self, skill_roots: rb_tools::skills::SkillRoots) -> Arc<dyn Hooks> {
        Arc::new(CoreNotes {
            jobs: self.jobs.clone(),
            skill_roots,
            store: self.store.clone(),
        })
    }
}

/// `name` as a producer name: the characters of the key rule, the rest
/// replaced, so `client:<name>` keys stay well formed.
fn client_name(name: &str) -> String {
    let cleaned: String = name
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    if cleaned.is_empty() {
        "client".to_string()
    } else {
        cleaned
    }
}

/// Characters of one instruction file of an added directory in its note.
const ROOT_INSTRUCTIONS_CHARS: usize = 3_000;
/// Characters of the plan restated after a compaction.
const PLAN_CHARS: usize = 8_000;
/// Characters of one skill's description in the listing.
const SKILL_DESCRIPTION_CHARS: usize = 250;

/// The notes the harness produces itself, as a `context.inject` producer:
///
/// - the skills `use_skill` can load, when there are any (said again when
///   the set changes, and after a compaction), to a top-level session;
/// - the directories besides the working directory the file tools may use,
///   with the instruction file of each (when they change, and after a
///   compaction);
/// - after a compaction, the session's plan file and its running background
///   jobs.
///
/// Each says the current state on every request. The delivery point drops a
/// note equal to the newest one with its key, so the model hears of a state
/// once, again when it changes, and again after a compaction summarized the
/// earlier note away.
struct CoreNotes {
    jobs: Arc<JobManager>,
    skill_roots: rb_tools::skills::SkillRoots,
    store: Arc<SessionStore>,
}

#[async_trait::async_trait]
impl Hooks for CoreNotes {
    fn wants(&self, event: HookEvent) -> bool {
        event == HookEvent::ContextInject
    }

    fn note_source(&self) -> String {
        "core".to_string()
    }

    async fn context_inject(&self, ctx: &InjectCtx) -> Vec<NoteSpec> {
        let mut notes = Vec::new();
        let cwd = PathBuf::from(&ctx.cwd);
        let roots = ctx.roots.clone();
        // A child agent was given its task and its tools: a list of skills
        // it may not be able to load would only distract it.
        let skill_roots = ctx.agent.is_none().then(|| self.skill_roots.clone());
        let read = tokio::task::spawn_blocking(move || {
            let skills = skill_roots.and_then(|roots| skills_note(&roots, &cwd));
            (skills, roots_note(&roots))
        })
        .await;
        if let Ok((skills, roots)) = read {
            notes.extend(skills);
            notes.extend(roots);
        }
        if ctx.reason == InjectReason::Compact {
            let plan = self.store.plan_path(&ctx.session_id);
            if let Ok(Some(note)) = tokio::task::spawn_blocking(move || plan_note(&plan)).await {
                notes.push(note);
            }
            notes.extend(jobs_note(&self.jobs, &ctx.session_id));
        }
        notes
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n[cut]");
    out
}

/// The skills `use_skill` can load.
fn skills_note(roots: &rb_tools::skills::SkillRoots, cwd: &Path) -> Option<NoteSpec> {
    let skills = rb_tools::skills::discover_skills_with_project(roots, Some(cwd));
    if skills.is_empty() {
        return None;
    }
    let mut text = String::from(
        "These skills can be loaded with the use_skill tool when a task matches one:\n",
    );
    for skill in &skills {
        let description = clip(skill.description.trim(), SKILL_DESCRIPTION_CHARS);
        text.push_str(&format!("- {}: {description}\n", skill.name));
    }
    Some(
        NoteSpec::new("skills", text.trim_end())
            .kind("skills")
            .on_compact(OnCompact::Reinject),
    )
}

/// The directories besides the working directory, and their instruction
/// files.
fn roots_note(roots: &[rb_schema::session::WorkspaceRoot]) -> Option<NoteSpec> {
    if roots.is_empty() {
        return None;
    }
    let mut text =
        String::from("Besides the working directory, the file tools may use these directories:\n");
    for root in roots {
        let access = match root.access {
            RootAccess::Read => "read only",
            RootAccess::ReadWrite => "read and write",
        };
        text.push_str(&format!("- {} ({access})\n", root.path));
    }
    for root in roots {
        let dir = Path::new(&root.path);
        let Some((path, content)) = ["AGENTS.md", "CLAUDE.md"].iter().find_map(|name| {
            let path = dir.join(name);
            // A root's file must not lead out of the root.
            let resolved = rb_tools::workspace::resolve_inside(&path, dir)?;
            let content = std::fs::read_to_string(resolved).ok()?;
            (!content.trim().is_empty()).then_some((path, content))
        }) else {
            continue;
        };
        text.push_str(&format!(
            "\nInstructions for work in {}, from {}:\n{}\n",
            root.path,
            path.display(),
            clip(content.trim(), ROOT_INSTRUCTIONS_CHARS)
        ));
    }
    Some(
        NoteSpec::new("roots", text.trim_end())
            .kind("roots")
            .on_compact(OnCompact::Reinject),
    )
}

/// The plan file, when the session has one.
fn plan_note(path: &Path) -> Option<NoteSpec> {
    let content = std::fs::read_to_string(path).ok()?;
    if content.trim().is_empty() {
        return None;
    }
    Some(
        NoteSpec::new(
            "plan",
            format!(
                "The plan of this session, from {}:\n{}",
                path.display(),
                clip(content.trim(), PLAN_CHARS)
            ),
        )
        .kind("plan"),
    )
}

/// The background jobs of the session that still run.
fn jobs_note(jobs: &JobManager, session_id: &str) -> Option<NoteSpec> {
    let running: Vec<_> = jobs
        .list(session_id)
        .into_iter()
        .filter(|job| job.status == rb_ipc::JobStatus::Running)
        .collect();
    if running.is_empty() {
        return None;
    }
    let mut text = String::from(
        "These background jobs you started still run. Each reports when it ends; job_output \
         reads what it wrote so far:\n",
    );
    for job in &running {
        text.push_str(&format!("- {}: {}\n", job.id, job.command));
    }
    Some(NoteSpec::new("jobs", text.trim_end()).kind("jobs"))
}

#[cfg(test)]
#[path = "inject_tests.rs"]
mod tests;
