//! What the session's scripts and config do to the prompt: the sections
//! they add, the replacements and removals they make, the variants offered
//! and selected (plugins 16.2 to 16.6). The engine's `rb.prompt` registry
//! freezes into a [`PromptPlan`] at the end of the load, and assembly reads
//! it.

use futures_util::future::BoxFuture;
use rb_schema::prompt::{AgentPatchInfo, AgentScope, Band, PromptConflict};
use rb_schema::registry::{Layer, Origin};
use std::sync::Arc;

/// The default cap of one plugin section, and the most a manifest may raise
/// it to (plugins 16.6).
pub const DEFAULT_SECTION_BYTES: usize = 8 * 1024;
pub const MAX_SECTION_BYTES: usize = 32 * 1024;
/// The default cap of the whole prompt.
pub const DEFAULT_TOTAL_BYTES: usize = 128 * 1024;
/// The wall time every builder of one assembly shares.
pub const BUILD_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// The core sections no plugin grant covers (plugins 16.2), nor the group
/// that holds one ([`is_protected`]). The user and a trusted project may
/// still replace or remove them. The instruction files carry the trust
/// boundary of the walk above the working directory, so no plugin speaks
/// for them. The texts the runtime's `prompt` component registers are
/// ordinary sections: a plugin with a grant may replace them.
pub const PROTECTED: [&str; 1] = ["core.instructions"];

/// The core sections, with `core.base` the group that stands for every
/// `core.base.*` section.
pub const CORE_IDS: [&str; 15] = [
    "core.base",
    "core.base.identity",
    "core.base.how_to_work",
    "core.base.tools",
    "core.base.changing_code",
    "core.base.verifying",
    "core.base.safety",
    "core.base.delegating",
    "core.base.communicating",
    "core.agent",
    "core.subagent",
    "core.reminders",
    "core.instructions",
    "core.env",
    "core.compact",
];

/// The core sections the runtime's `prompt` component defines with
/// `rb.prompt.core`: every core id but the group and the agent's own prompt.
pub fn is_definable_core(id: &str) -> bool {
    is_core(id) && id != "core.base" && id != "core.agent"
}

/// The system prompt of the summary request at compaction. It is no part of
/// the session's prompt, and a summary needs one, so it is replaced and
/// never removed.
pub const COMPACT_ID: &str = "core.compact";

/// Whether no plugin may replace or remove `id`: a protected section, or a
/// group that holds one. Replacing `core.base` replaces every `core.base.*`
/// section, `core.base.safety` among them.
pub fn is_protected(id: &str) -> bool {
    PROTECTED.iter().any(|protected| {
        *protected == id
            || protected
                .strip_prefix(id)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

pub fn is_core(id: &str) -> bool {
    CORE_IDS.contains(&id)
}

/// Whether a section exists only in the top-level shape, so a replacement
/// scoped to child agents names no session (plugins 16.3 rule 7).
pub fn top_level_only(id: &str) -> bool {
    id == "core.base" || id.starts_with("core.base.")
}

/// Whether a section exists only in the child shape.
pub fn child_only(id: &str) -> bool {
    id == "core.subagent"
}

/// What a builder is told (lua-api 5 `PromptCtx`, without the plugin's
/// options, which the builder holds). No session id and no permission mode:
/// either one in a cached band would break the cache or go stale.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BuildCtx {
    pub cwd: String,
    pub project_root: Option<String>,
    pub agent: Option<String>,
    pub is_child: bool,
    pub provider: String,
    pub model: String,
    /// What the machine found for the core section the builder makes, the
    /// one place its facts reach Lua: `ctx.env` for `core.env`,
    /// `ctx.instructions` for `core.instructions`, `ctx.read_file` for
    /// `core.compact`. `None` for every other section.
    pub facts: Option<Arc<CoreFacts>>,
}

/// The facts of a core section, gathered by Rust before its builder runs.
/// They are part of the builder's memo key: a builder runs again when they
/// change and not otherwise.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CoreFacts {
    Env(super::env::EnvFacts),
    Instructions(Vec<super::instructions::InstructionFile>),
    /// Where `ctx.read_file` looks for a prompt file: the trusted project's
    /// `.rustbucket/` and then the config dir. The files are read at the call, so
    /// this builder is never memoized.
    Files(PromptFileRoots),
}

/// The directories a prompt file such as `COMPACT.md` is looked up in.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PromptFileRoots {
    pub config_dir: Option<std::path::PathBuf>,
    pub cwd: std::path::PathBuf,
    /// Whether the project's `.rustbucket/` counts: a workspace the user trusts.
    pub project_files: bool,
}

impl PromptFileRoots {
    /// The text of the prompt file `name` (a plain file name ending in
    /// `.md`), from the project's `.rustbucket/` first, then the config dir, and
    /// whether it was the project's. Blocking file IO.
    pub fn read(&self, name: &str) -> Result<Option<(String, bool)>, String> {
        rb_schema::prompt::check_instruction_file_name(name)?;
        if !name.ends_with(".md") {
            return Err(format!("{name:?} is not a .md file"));
        }
        Ok(super::base::find_override(
            self.config_dir.as_deref(),
            &self.cwd,
            name,
            self.project_files,
        ))
    }
}

/// A section whose text is made at assembly: a plugin's Lua function.
pub trait SectionBuilder: Send + Sync {
    /// The text, `None` or blank for no section. `budget` is what is left
    /// of the time every builder of the assembly shares.
    fn build(
        &self,
        ctx: BuildCtx,
        budget: std::time::Duration,
    ) -> BoxFuture<'static, Result<Option<String>, String>>;
}

/// The text of a section.
#[derive(Clone)]
pub enum SectionBody {
    Text(String),
    Build(Arc<dyn SectionBuilder>),
}

impl std::fmt::Debug for SectionBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(text) => f.debug_tuple("Text").field(text).finish(),
            Self::Build(_) => f.write_str("Build"),
        }
    }
}

/// A section a plugin, the user or the project added.
#[derive(Clone, Debug)]
pub struct AddedSection {
    pub id: String,
    pub band: Band,
    /// 0 to 100 within the owner's group.
    pub order: u8,
    pub agents: AgentScope,
    pub owner: Origin,
    pub body: SectionBody,
    /// A plugin section's cap. `None` for the user's and the project's.
    pub max_bytes: Option<usize>,
    /// The owner's place in the load order: plugins first, by load order.
    pub rank: usize,
}

/// Text in place of a section's, or the section taken out.
#[derive(Clone, Debug)]
pub struct SectionAct {
    pub section: String,
    pub owner: Origin,
    pub agents: AgentScope,
    pub kind: ActKind,
}

#[derive(Clone, Debug)]
pub enum ActKind {
    Replace(SectionBody),
    Remove,
    /// The user selected a variant a plugin offered: its text, written by
    /// the plugin `from`.
    Select {
        variant: String,
        text: String,
        from: Origin,
    },
}

/// A variant a plugin offers for a section. Nothing changes until the user
/// selects it.
#[derive(Clone, Debug)]
pub struct Offer {
    pub section: String,
    pub id: String,
    pub label: Option<String>,
    pub owner: Origin,
    pub text: String,
}

/// Everything the session's scripts and config did to the prompt, frozen at
/// the end of the load.
#[derive(Clone, Debug, Default)]
pub struct PromptPlan {
    pub added: Vec<AddedSection>,
    pub acts: Vec<SectionAct>,
    pub offers: Vec<Offer>,
    pub conflicts: Vec<PromptConflict>,
    pub agent_patches: Vec<AgentPatchInfo>,
    /// `prompt.max_total_bytes`, `None` for the default.
    pub max_total_bytes: Option<usize>,
    /// `prompt.instruction_files`, `None` for the default names.
    pub instruction_files: Option<Vec<String>>,
    /// `prompt.global_instruction_file`, `None` for the default name.
    pub global_instruction_file: Option<String>,
    /// `prompt.instructions`: the byte caps of the instruction files.
    pub instruction_caps: InstructionCaps,
    /// `prompt.env`: which facts the environment block is told.
    pub env: EnvOptions,
    /// The core sections the runtime's `prompt` component defined, in the
    /// order it defined them. Empty when the component is off or failed:
    /// assembly then falls back to the built-in copy.
    pub core: Vec<CoreSection>,
    /// A plugin that replaces the runtime's `prompt` component is loaded:
    /// a core section it leaves out is its choice, and stays out.
    pub component_replaced: bool,
    /// The enabled plugins that have a say in the prompt.
    pub plugins: Vec<String>,
    /// The agents' prompt functions, by the key `AgentPrompt::LuaFunction`
    /// names: each a builder of the agent's `core.agent` text.
    pub agent_prompts: std::collections::BTreeMap<String, SectionBody>,
}

/// A core section as the `prompt` component defined it.
#[derive(Clone, Debug)]
pub struct CoreSection {
    pub id: String,
    pub owner: Origin,
    pub body: SectionBody,
    /// Defined by the runtime's own copy of the component, not by a plugin
    /// that replaces it. Its builder's failure falls back to the built-in
    /// copy, and only it reads files (`ctx.read_file`).
    pub runtime: bool,
}

/// The byte caps of the instruction files (`rb.opt.prompt.instructions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstructionCaps {
    /// Most bytes kept from one file.
    pub max_file_bytes: usize,
    /// Most bytes kept across all of them.
    pub max_total_bytes: usize,
}

impl Default for InstructionCaps {
    fn default() -> Self {
        Self {
            max_file_bytes: rb_schema::prompt::DEFAULT_INSTRUCTION_FILE_BYTES,
            max_total_bytes: rb_schema::prompt::DEFAULT_INSTRUCTION_TOTAL_BYTES,
        }
    }
}

/// Which facts the environment block holds (`rb.opt.prompt.env`). A fact
/// switched off is not probed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnvOptions {
    /// Whether the directory is a git checkout, its branch, and whether it
    /// is a linked worktree.
    pub git: bool,
    /// The local date.
    pub date: bool,
    /// The platform, the architecture and the kernel.
    pub platform: bool,
}

impl Default for EnvOptions {
    fn default() -> Self {
        Self {
            git: true,
            date: true,
            platform: true,
        }
    }
}

impl PromptPlan {
    /// The core section `id` the `prompt` component defined.
    pub fn core_section(&self, id: &str) -> Option<&CoreSection> {
        self.core.iter().find(|section| section.id == id)
    }

    /// Whether the `prompt` component defined no `core.base.*` section: it
    /// is off or failed, and assembly uses the built-in copy of the core
    /// text. The model never gets an empty system prompt.
    pub fn falls_back(&self) -> bool {
        !self.core.iter().any(|s| s.id.starts_with("core.base."))
    }

    /// Whether the built-in copy stands in for core section `id`, which the
    /// component did not define. The runtime's own copy defines every one,
    /// so one it left out means it failed partway, and the built-in copy
    /// fills each gap: no prompt goes without its safety section or the
    /// instruction files. A replacement of the component chooses what it
    /// defines, unless it defined no base prompt at all.
    pub fn fills_in(&self, id: &str) -> bool {
        self.core_section(id).is_none() && (!self.component_replaced || self.falls_back())
    }
}

/// How strongly an act binds: the project's word over the user's, the user's
/// selection over a plugin's own replacement (plugins 16.3).
pub(crate) fn act_rank(act: &SectionAct) -> u8 {
    match (&act.kind, act.owner.layer) {
        (_, Layer::Project) => 4,
        (ActKind::Select { .. }, _) => 2,
        (_, Layer::User | Layer::Session | Layer::Injected) => 3,
        (_, Layer::Plugin | Layer::Builtin) => 1,
    }
}

/// A plugin's text is wrapped so the model can tell it from core and user
/// text (plugins 16.8), with any harness tag inside it defused.
pub fn wrap_plugin_text(plugin: &str, id: &str, text: &str) -> String {
    format!(
        "<plugin-section plugin=\"{plugin}\" id=\"{id}\">\n{}\n</plugin-section>",
        escape_harness_tags(text)
    )
}

/// `text` with the `<` of every harness tag (`<plugin-section`,
/// `<reminder`, opening or closing, any case, spaces allowed) replaced by
/// `&lt;`, so plugin text cannot close its wrapper or forge a note.
pub fn escape_harness_tags(text: &str) -> String {
    const TAGS: [&str; 2] = ["plugin-section", "reminder"];
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (at, _) in text.match_indices('<') {
        let mut i = at + 1;
        let skip_space = |i: &mut usize| {
            while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
                *i += 1;
            }
        };
        skip_space(&mut i);
        if i < bytes.len() && bytes[i] == b'/' {
            i += 1;
            skip_space(&mut i);
        }
        let tag = TAGS.iter().any(|tag| {
            let end = i + tag.len();
            end <= bytes.len()
                && bytes[i..end].eq_ignore_ascii_case(tag.as_bytes())
                && bytes
                    .get(end)
                    .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        });
        if tag {
            out.push_str(&text[last..at]);
            out.push_str("&lt;");
            last = at + 1;
        }
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_tags_are_defused_in_any_spelling() {
        let text = "a <reminder source=\"core\"> b </ Reminder> c < plugin-section x> d \
                    <plugin-sectionx> e <reminders> f <b>";
        let escaped = escape_harness_tags(text);
        assert_eq!(
            escaped,
            "a &lt;reminder source=\"core\"> b &lt;/ Reminder> c &lt; plugin-section x> d \
             <plugin-sectionx> e <reminders> f <b>"
        );
    }

    #[test]
    fn plugin_text_is_wrapped_with_its_owner_and_id() {
        assert_eq!(
            wrap_plugin_text("git", "git.rules", "x </plugin-section> y"),
            "<plugin-section plugin=\"git\" id=\"git.rules\">\nx &lt;/plugin-section> y\n</plugin-section>"
        );
    }
}
