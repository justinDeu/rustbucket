//! System prompt assembly.
//!
//! The prompt is an ordered list of named sections (plugins 16), each with
//! an owner, in three bands. Each band is one system block, ordered from
//! the most stable to the least so the provider's prompt cache can reuse
//! the longest possible prefix:
//!
//! 1. `role`, flagged for caching: who the agent is. A top-level session
//!    gets the `core.base.*` sections (the user's `SYSTEM.md` replaces
//!    them all), or the prompt of the agent it runs as in their place. A
//!    child agent gets its definition's prompt (`core.agent`) and the
//!    subagent contract (`core.subagent`). Then the sections plugins, the
//!    user and the project added, `APPEND_SYSTEM.md`, the client's addition,
//!    and last `core.reminders`, which says what notes are.
//! 2. `context`, flagged for caching: the instruction files
//!    (`core.instructions`), then added standing rules.
//! 3. `env`, not flagged: working directory, platform, git state, date
//!    (`core.env`). It is the only block that differs between two sessions
//!    in one project, so it comes last.
//!
//! Nothing that changes from one request to the next may enter any block.
//! [`SessionPrompt`] assembles the blocks once and replays the same bytes for
//! the rest of the session, and the session keeps them
//! (`SessionRecord::prompt`) so a resume replays them too, until `/reload`
//! or a compaction assembles them again.

mod assemble;
mod base;
mod env;
mod instructions;
pub mod sections;

pub use assemble::{AgentInput, AssemblyInputs};
pub use base::HARNESS_PLACEHOLDER;
pub use env::{EnvFacts, format_env_block, local_date};
pub use instructions::{InstructionFile, render as render_instructions};
pub use sections::{
    ActKind, AddedSection, BuildCtx, CoreFacts, CoreSection, EnvOptions, InstructionCaps, Offer,
    PromptFileRoots, PromptPlan, SectionAct, SectionBody, SectionBuilder,
};

use rb_providers::SystemBlock;
use rb_schema::prompt::{
    AgentPatchInfo, EpochReason, PromptChange, PromptReport, PromptSnapshot, Shape, SnapshotFrom,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The name the agent is told it runs as. The prompt text refers to it
/// through a placeholder, so this is the one place to change on a rename.
pub const HARNESS_NAME: &str = "rustbucket";

/// Told each time a session assembles its prompt anew. The engine compares
/// the result with the last session of the same config and returns what
/// changed (plugins 16.8).
pub trait PromptObserver: Send + Sync {
    fn assembled(&self, snapshot: &PromptSnapshot) -> Vec<PromptChange>;
}

/// The prompt a session sends, with where it came from.
#[derive(Clone)]
struct Current {
    snapshot: Arc<PromptSnapshot>,
    from: SnapshotFrom,
    changes: Vec<PromptChange>,
}

#[derive(Default)]
struct State {
    shape: Shape,
    current: Option<Current>,
    /// Text the client asked to add after the base prompt, for this session
    /// only.
    append: Option<String>,
    /// The current prompt came from the session's log and no request of this
    /// process sent it yet, so the client's options may still change it.
    replay_unused: bool,
    /// Why the next assembly happens, when it is not the first.
    pending_epoch: Option<EpochReason>,
    /// A fresh assembly the session record does not hold yet.
    unsaved: Option<(PromptSnapshot, Option<EpochReason>)>,
}

/// A session's system prompt: assembled on first use, then replayed as is.
///
/// Prompt caching is a prefix match over the bytes of a request, so the
/// system blocks must be byte-identical from one request to the next. Their
/// inputs are not that stable: the user edits an instruction file, a checkout
/// changes the branch, the date rolls over, a plugin is turned off.
/// Assembling once per session and replaying the result keeps the prefix
/// fixed. A new handle (a new session, or `/reload`) reads the current state.
pub struct SessionPrompt {
    config_dir: Option<PathBuf>,
    /// Whether the project's `.rustbucket/SYSTEM.md`, `APPEND_SYSTEM.md` and
    /// `COMPACT.md` are read. They replace parts of the role prompt, so the
    /// host turns them on for a trusted workspace only.
    project_files: bool,
    plan: Arc<PromptPlan>,
    observer: Mutex<Option<Arc<dyn PromptObserver>>>,
    state: Mutex<State>,
    /// Held while the prompt is assembled, so two requests that race build
    /// it once.
    assembling: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for SessionPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionPrompt")
            .field("config_dir", &self.config_dir)
            .field("shape", &self.get_shape())
            .finish_non_exhaustive()
    }
}

impl Default for SessionPrompt {
    fn default() -> Self {
        Self::new(None)
    }
}

impl SessionPrompt {
    /// `config_dir` is the user's config directory, the home of the global
    /// `AGENTS.md`, `SYSTEM.md`, and `APPEND_SYSTEM.md`. `None` leaves those
    /// out, which is what a caller with no config (a test) wants.
    pub fn new(config_dir: Option<PathBuf>) -> Self {
        Self {
            config_dir,
            project_files: false,
            plan: Arc::new(PromptPlan::default()),
            observer: Mutex::new(None),
            state: Mutex::new(State::default()),
            assembling: tokio::sync::Mutex::new(()),
        }
    }

    /// Read the project's `.rustbucket/` prompt files too (off by default).
    pub fn project_files(mut self, read: bool) -> Self {
        self.project_files = read;
        self
    }

    /// The shape of the prompt: top-level (the default) or a child agent's.
    pub fn shape(self, shape: Shape) -> Self {
        self.state().shape = shape;
        self
    }

    /// Give the session the prompt of `shape`, as `rustbucket run --child` does.
    /// `false` when the prompt is already in use. A prompt a resume replays
    /// of another shape is dropped.
    pub fn set_shape(&self, shape: Shape) -> bool {
        let mut state = self.state();
        if state.shape == shape {
            return true;
        }
        if state.current.is_some() {
            if !state.replay_unused {
                return false;
            }
            drop_replay(&mut state);
        }
        state.shape = shape;
        true
    }

    /// What the session's scripts and config did to the prompt.
    pub fn plan(mut self, plan: Arc<PromptPlan>) -> Self {
        self.plan = plan;
        self
    }

    /// Who hears of each fresh assembly.
    pub fn set_observer(&self, observer: Arc<dyn PromptObserver>) {
        *self.observer.lock().unwrap_or_else(|e| e.into_inner()) = Some(observer);
    }

    /// Take over what `old`, the prompt of the runtime this one replaces,
    /// holds for the session: the client's addition, and with `keep` the
    /// prompt itself. Without `keep` the next request assembles anew, for
    /// `reason`.
    pub fn adopt(&self, old: &SessionPrompt, keep: bool, reason: EpochReason) {
        let mut from = old.state();
        let mut state = self.state();
        state.append = from.append.clone();
        state.shape = from.shape;
        if keep {
            state.current = from.current.clone();
            state.replay_unused = from.replay_unused;
            state.pending_epoch = from.pending_epoch;
            state.unsaved = from.unsaved.take();
        } else {
            state.current = None;
            state.replay_unused = false;
            state.pending_epoch = Some(reason);
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the project's prompt files are read.
    pub fn reads_project_files(&self) -> bool {
        self.project_files
    }

    pub fn get_shape(&self) -> Shape {
        self.state().shape
    }

    pub fn get_plan(&self) -> &Arc<PromptPlan> {
        &self.plan
    }

    /// The client's addition, as set.
    pub fn append(&self) -> Option<String> {
        self.state().append.clone()
    }

    /// Add `text` after the base prompt of this session, as an
    /// `APPEND_SYSTEM.md` would. Returns `false` when the prompt is already
    /// in use: it is replayed unchanged for the cache's sake, so a late
    /// addition could not take effect. A prompt a resume replays and nothing
    /// sent yet takes the same addition as it is, and drops itself for
    /// another.
    pub fn set_append(&self, text: String) -> bool {
        let mut state = self.state();
        if state.current.is_some() {
            if !state.replay_unused {
                return false;
            }
            let same = state.current.as_ref().is_some_and(|current| {
                current
                    .snapshot
                    .texts
                    .iter()
                    .find(|t| t.id == "session.append")
                    .map(|t| t.text.as_str())
                    .unwrap_or("")
                    == text.trim()
            });
            if !same {
                drop_replay(&mut state);
            }
        }
        state.append = Some(text);
        true
    }

    /// Whether the session may still run as an agent: nothing sent its
    /// prompt yet. Changes nothing: [`take_agent`](Self::take_agent) does.
    pub fn can_take_agent(&self) -> bool {
        let state = self.state();
        state.current.is_none() || state.replay_unused
    }

    /// The session runs as `agent` from now on: a prompt a resume replays
    /// for another agent is dropped.
    pub fn take_agent(&self, agent: &str) {
        let mut state = self.state();
        let other = state
            .current
            .as_ref()
            .is_some_and(|current| current.snapshot.agent.as_deref() != Some(agent));
        if other && state.replay_unused {
            drop_replay(&mut state);
        }
    }

    /// The prompt is in use: from now on it is replayed as it is, and nothing
    /// that shapes it can change.
    pub fn is_assembled(&self) -> bool {
        let state = self.state();
        state.current.is_some() && !state.replay_unused
    }

    /// The config directory this prompt reads its global files from.
    pub fn config_dir(&self) -> Option<&Path> {
        self.config_dir.as_deref()
    }

    /// Replay `snapshot`, the prompt a resumed session kept, instead of
    /// assembling one. The session takes its shape: a child's run resumed
    /// stays a child. Ignored once the prompt was assembled.
    pub fn resume(&self, snapshot: PromptSnapshot) {
        let mut state = self.state();
        if state.current.is_some() {
            return;
        }
        state.shape = snapshot.shape;
        state.current = Some(Current {
            snapshot: Arc::new(snapshot),
            from: SnapshotFrom::ResumedSnapshot,
            changes: Vec::new(),
        });
        state.replay_unused = true;
    }

    /// Assemble the prompt again before the next request, for `reason`. The
    /// session records the point as a prompt epoch.
    pub fn reassemble(&self, reason: EpochReason) {
        let mut state = self.state();
        state.current = None;
        state.replay_unused = false;
        state.pending_epoch = Some(reason);
    }

    /// The system blocks of the session.
    ///
    /// `inputs` do not change during a session, so the first call decides
    /// the result and later calls return the same blocks.
    pub async fn system_blocks(&self, inputs: &AssemblyInputs) -> Vec<SystemBlock> {
        let snapshot = self.ensure(inputs).await;
        blocks_of(&snapshot)
    }

    /// The prompt, assembled when it is not yet.
    pub async fn ensure(&self, inputs: &AssemblyInputs) -> Arc<PromptSnapshot> {
        if let Some(current) = self.take_current() {
            return current;
        }
        let _assembling = self.assembling.lock().await;
        if let Some(current) = self.take_current() {
            return current;
        }
        let (append, shape) = {
            let state = self.state();
            (state.append.clone(), state.shape)
        };
        let snapshot = self.assemble(shape, append.as_deref(), inputs).await;
        let observer = self
            .observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let changes = observer
            .map(|observer| observer.assembled(&snapshot))
            .unwrap_or_default();
        let snapshot = Arc::new(snapshot);
        let mut state = self.state();
        let reason = state.pending_epoch.take();
        state.unsaved = Some(((*snapshot).clone(), reason));
        state.current = Some(Current {
            snapshot: snapshot.clone(),
            from: SnapshotFrom::SessionStart,
            changes,
        });
        state.replay_unused = false;
        snapshot
    }

    /// The current prompt, marked as sent.
    fn take_current(&self) -> Option<Arc<PromptSnapshot>> {
        let mut state = self.state();
        let snapshot = state.current.as_ref()?.snapshot.clone();
        state.replay_unused = false;
        Some(snapshot)
    }

    /// A fresh assembly the session record does not hold yet, and why it
    /// happened when it was not the first. Taken once.
    pub fn take_unsaved(&self) -> Option<(PromptSnapshot, Option<EpochReason>)> {
        self.state().unsaved.take()
    }

    /// Assemble a prompt of `shape` for a report, without making it the
    /// session's.
    pub async fn preview(&self, shape: Shape, inputs: &AssemblyInputs) -> PromptSnapshot {
        let append = match shape {
            Shape::TopLevel => self.state().append.clone(),
            Shape::Child => None,
        };
        self.assemble(shape, append.as_deref(), inputs).await
    }

    async fn assemble(
        &self,
        shape: Shape,
        append: Option<&str>,
        inputs: &AssemblyInputs,
    ) -> PromptSnapshot {
        let settings = assemble::Settings {
            config_dir: self.config_dir.as_deref(),
            project_files: self.project_files,
            shape,
            plan: &self.plan,
            append,
        };
        assemble::assemble(&settings, inputs).await
    }

    /// The prompt the session sends, where it came from and what changed in
    /// it, or `None` before it is assembled.
    pub fn current(&self) -> Option<(Arc<PromptSnapshot>, SnapshotFrom, Vec<PromptChange>)> {
        let state = self.state();
        state
            .current
            .as_ref()
            .map(|c| (c.snapshot.clone(), c.from, c.changes.clone()))
    }
}

/// Put a fresh assembly of `prompt` into `session`, which then keeps it for
/// a resume, and mark the point when it is not the session's first prompt.
pub fn record_fresh(prompt: &SessionPrompt, session: &mut crate::session::SessionRecord) {
    let Some((snapshot, reason)) = prompt.take_unsaved() else {
        return;
    };
    if let Some(reason) = reason
        && session.prompt.is_some()
    {
        session.prompt_epochs.push(rb_schema::prompt::PromptEpoch {
            at_message: session.messages.len(),
            reason,
        });
    }
    session.prompt = Some(snapshot);
}

/// What assembly is told of the agent a session runs as.
pub fn agent_input(agent: &crate::agents::AgentDefinition) -> AgentInput {
    use crate::agents::AgentPrompt;
    let (prompt, function) = match &agent.prompt {
        AgentPrompt::Text { text } => (text.clone(), None),
        // The plan holds the function, and assembly runs it.
        AgentPrompt::LuaFunction { name } => (String::new(), Some(name.clone())),
    };
    AgentInput {
        name: agent.name.clone(),
        prompt,
        function,
    }
}

fn drop_replay(state: &mut State) {
    state.current = None;
    state.replay_unused = false;
    state.pending_epoch = Some(EpochReason::Resume);
}

/// The system blocks a snapshot sends.
pub fn blocks_of(snapshot: &PromptSnapshot) -> Vec<SystemBlock> {
    snapshot
        .blocks
        .iter()
        .map(|block| SystemBlock {
            text: block.text.clone(),
            cache: block.cache,
        })
        .collect()
}

/// The report of `snapshot` (plugins 16.7).
pub fn report(
    snapshot: &PromptSnapshot,
    from: SnapshotFrom,
    changes: Vec<PromptChange>,
    agent_patches: &[AgentPatchInfo],
) -> PromptReport {
    let bands = snapshot
        .blocks
        .iter()
        .map(|block| rb_schema::prompt::BandInfo {
            band: block.band,
            bytes: block.text.len() as u64,
            cached: block.cache,
            sha256: assemble::sha256_hex(block.text.as_bytes()),
        })
        .collect();
    let total_bytes = snapshot.total_bytes();
    PromptReport {
        agent: snapshot.agent.clone(),
        shape: snapshot.shape,
        sections: snapshot.sections.clone(),
        bands,
        total_bytes,
        est_tokens: total_bytes / 4,
        conflicts: snapshot.conflicts.clone(),
        dropped: snapshot.dropped.clone(),
        agent_patches: agent_patches
            .iter()
            .filter(|patch| snapshot.agent.as_deref() == Some(patch.agent.as_str()))
            .cloned()
            .collect(),
        snapshot_from: from,
        changes,
        texts: snapshot.texts.clone(),
    }
}

/// The system prompt of the request that summarizes a conversation at
/// compaction: `core.compact`, which the runtime's `prompt` component
/// defines and the user may replace. Made fresh each time: compaction is
/// rare, and its request shares no cached prefix with the session's own.
/// When nothing defines it, or its builder fails or makes nothing, the
/// built-in copy (`COMPACT.md`, then the default text) stands in, so the
/// summary never goes without instructions.
pub async fn compaction_prompt(
    prompt: Option<&SessionPrompt>,
    config_dir: Option<&Path>,
    cwd: &Path,
    project_files: bool,
) -> String {
    let roots = PromptFileRoots {
        config_dir: config_dir.map(Path::to_path_buf),
        cwd: cwd.to_path_buf(),
        project_files,
    };
    if let Some(prompt) = prompt
        && let Some((body, runtime)) = compact_body(prompt)
    {
        let shape = prompt.get_shape();
        let ctx = BuildCtx {
            cwd: cwd.to_string_lossy().into_owned(),
            project_root: assemble::project_root(cwd),
            agent: None,
            is_child: shape == Shape::Child,
            provider: String::new(),
            model: String::new(),
            // Only the runtime's own builder reads the prompt files: a
            // replacement's would read the user's config directory past its
            // own fs capability.
            facts: runtime.then(|| Arc::new(CoreFacts::Files(roots.clone()))),
        };
        let made = match body {
            SectionBody::Text(text) => Ok(Some(text)),
            SectionBody::Build(builder) => {
                let budget = sections::BUILD_BUDGET;
                match tokio::time::timeout(budget, builder.build(ctx, budget)).await {
                    Ok(made) => made,
                    Err(_) => Err(format!("ran past {} s", budget.as_secs())),
                }
            }
        };
        match made {
            Ok(Some(text)) if !text.trim().is_empty() => return text.trim().to_string(),
            Ok(_) => tracing::warn!("core.compact made no text: the built-in prompt stands in"),
            Err(error) => tracing::warn!(
                %error,
                "the builder of core.compact failed: the built-in prompt stands in"
            ),
        }
    } else if prompt.is_some_and(|p| p.get_plan().falls_back()) {
        tracing::error!(
            "the runtime's prompt component is off or failed: the compaction prompt is the \
             built-in copy"
        );
    }
    match tokio::task::spawn_blocking(move || {
        base::compact_prompt(roots.config_dir.as_deref(), &roots.cwd, roots.project_files)
    })
    .await
    {
        Ok(prompt) => prompt,
        Err(err) => {
            tracing::error!(error = %err, "reading the compaction prompt failed");
            base::default_compact_prompt()
        }
    }
}

/// The text of `core.compact` in `prompt`: what the `prompt` component
/// defined, under the highest replacement that covers the session, and
/// whether it is the runtime's own copy's.
fn compact_body(prompt: &SessionPrompt) -> Option<(SectionBody, bool)> {
    let plan = prompt.get_plan();
    let shape = prompt.get_shape();
    let mut acts: Vec<(usize, &SectionAct)> = plan
        .acts
        .iter()
        .enumerate()
        .filter(|(_, act)| act.section == sections::COMPACT_ID && act.agents.covers(shape, None))
        .collect();
    acts.sort_by_key(|(index, act)| std::cmp::Reverse((sections::act_rank(act), *index)));
    match acts.first().map(|(_, act)| &act.kind) {
        Some(ActKind::Replace(body)) => Some((body.clone(), false)),
        Some(ActKind::Select { text, .. }) => Some((SectionBody::Text(text.clone()), false)),
        // A summary needs a prompt: a removal registers nowhere, and one
        // that got here leaves the component's text.
        Some(ActKind::Remove) | None => plan
            .core_section(sections::COMPACT_ID)
            .map(|section| (section.body.clone(), section.runtime)),
    }
}

/// The built-in base prompt, every `core.base.*` section joined.
pub fn default_system_prompt() -> String {
    base::default_system_prompt()
}

/// The built-in copy of the core section `id`'s text, for the sections that
/// have one. A section a session or the machine fills in (`core.agent`,
/// `core.instructions`, `core.env`) has none.
pub fn builtin_text(id: &str) -> Option<String> {
    match id {
        "core.base" => Some(base::default_system_prompt()),
        "core.subagent" => Some(base::subagent_contract()),
        "core.reminders" => Some(base::reminders()),
        "core.compact" => Some(base::default_compact_prompt()),
        _ => base::CORE_BASE
            .iter()
            .find(|(core, _)| *core == id)
            .map(|(_, text)| base::core_text(text)),
    }
}

#[cfg(test)]
mod tests;
