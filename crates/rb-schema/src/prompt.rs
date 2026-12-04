//! The system prompt as named sections (plugins 16): the bands, who owns
//! each section, the report `GetPrompt` answers with, and the snapshot a
//! session keeps so a resume sends the bytes it started with.

use crate::registry::Origin;
use serde::{Deserialize, Serialize};

/// Names tried in each directory for its instruction file, in order. The
/// default of `rb.opt.prompt.instruction_files`.
pub const DEFAULT_INSTRUCTION_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// Name of the global instruction file in the config dir. The default of
/// `rb.opt.prompt.global_instruction_file`.
pub const DEFAULT_GLOBAL_INSTRUCTION_FILE: &str = "AGENTS.md";

/// Most bytes kept from one instruction file by default: 32 KiB, about 8K
/// tokens. `rb.opt.prompt.instructions.max_file_bytes`.
pub const DEFAULT_INSTRUCTION_FILE_BYTES: usize = 32 * 1024;

/// Most bytes kept across all instruction files by default: 64 KiB, about
/// 16K tokens. `rb.opt.prompt.instructions.max_total_bytes`.
pub const DEFAULT_INSTRUCTION_TOTAL_BYTES: usize = 64 * 1024;

/// The most either instruction cap may be raised to. A file goes into every
/// request of a session with no tool call, so the bound is a cost control.
pub const MAX_INSTRUCTION_BYTES: usize = 256 * 1024;

/// Most names `instruction_files` may hold. Each costs a stat per directory
/// of the working directory's ancestry on every prompt assembly.
pub const MAX_INSTRUCTION_FILE_NAMES: usize = 8;

/// Check one instruction file name: a plain file name, so a config file can
/// not point the walk at another directory. The reach rule that keeps a
/// symlink inside its scope applies on top of this.
pub fn check_instruction_file_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("instruction file names must not be empty".into());
    }
    if name != name.trim() {
        return Err(format!(
            "instruction file name {name:?} has surrounding whitespace"
        ));
    }
    if name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return Err(format!(
            "instruction file name {name:?} must be a file name, not a path"
        ));
    }
    if name.len() > 255 {
        return Err("instruction file names are at most 255 bytes".into());
    }
    Ok(())
}

/// Check the `instruction_files` list: 1 to [`MAX_INSTRUCTION_FILE_NAMES`]
/// valid names, none twice.
pub fn check_instruction_files(names: &[String]) -> Result<(), String> {
    if names.is_empty() {
        return Err("prompt.instruction_files must name at least one file".into());
    }
    if names.len() > MAX_INSTRUCTION_FILE_NAMES {
        return Err(format!(
            "prompt.instruction_files holds at most {MAX_INSTRUCTION_FILE_NAMES} names"
        ));
    }
    for (i, name) in names.iter().enumerate() {
        check_instruction_file_name(name).map_err(|e| format!("prompt.instruction_files: {e}"))?;
        if names[..i].contains(name) {
            return Err(format!("prompt.instruction_files names {name:?} twice"));
        }
    }
    Ok(())
}

/// A band of the system prompt. Each band is one system block, in this
/// order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Band {
    /// Who the agent is and how it works. Cached.
    Role,
    /// Standing rules: instruction files, plugin rules. Cached.
    Context,
    /// Per-session facts: working directory, platform, git, date. Not
    /// cached.
    Env,
}

impl Band {
    pub const ALL: [Band; 3] = [Band::Role, Band::Context, Band::Env];

    pub fn as_str(self) -> &'static str {
        match self {
            Band::Role => "role",
            Band::Context => "context",
            Band::Env => "env",
        }
    }

    pub fn from_word(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|band| band.as_str() == word)
    }

    /// Whether the band's block is flagged for the provider's cache.
    pub fn cached(self) -> bool {
        self != Band::Env
    }
}

/// Which prompt a session gets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    /// The session the user talks to: the base prompt, or the agent it runs
    /// as in its place.
    #[default]
    TopLevel,
    /// A child agent: its own prompt and the subagent contract.
    Child,
}

/// The agents a section applies to: `"*"`, `"top"`, `"children"` or names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AgentScope {
    #[default]
    All,
    Top,
    Children,
    Names(Vec<String>),
}

impl AgentScope {
    /// Read `"*"`, `"top"`, `"children"` or a list of agent names.
    pub fn parse(value: &serde_json::Value) -> Result<Self, String> {
        match value {
            serde_json::Value::String(word) => match word.as_str() {
                "*" => Ok(Self::All),
                "top" => Ok(Self::Top),
                "children" => Ok(Self::Children),
                other => Err(format!(
                    "agents: {other:?} is not \"*\", \"top\", \"children\" or a list of agent names"
                )),
            },
            serde_json::Value::Array(items) => {
                let mut names = Vec::with_capacity(items.len());
                for item in items {
                    match item.as_str() {
                        Some(name) if !name.is_empty() => names.push(name.to_string()),
                        _ => return Err("agents: a list holds agent names".to_string()),
                    }
                }
                Ok(Self::Names(names))
            }
            _ => Err("agents: expected \"*\", \"top\", \"children\" or a list".to_string()),
        }
    }

    /// Whether a session of `shape` running as `agent` is in scope.
    pub fn covers(&self, shape: Shape, agent: Option<&str>) -> bool {
        match self {
            Self::All => true,
            Self::Top => shape == Shape::TopLevel,
            Self::Children => shape == Shape::Child,
            Self::Names(names) => agent.is_some_and(|agent| names.iter().any(|n| n == agent)),
        }
    }

    /// The scope as words for a report: `*`, `top`, `children` or the
    /// names.
    pub fn words(&self) -> Vec<String> {
        match self {
            Self::All => vec!["*".to_string()],
            Self::Top => vec!["top".to_string()],
            Self::Children => vec!["children".to_string()],
            Self::Names(names) => names.clone(),
        }
    }

    /// The members of the scope: `top`, and the child agents by name, out of
    /// the agents `known`.
    pub fn members(&self, known: &[String]) -> Vec<String> {
        let top = || std::iter::once("top".to_string());
        match self {
            Self::All => top().chain(known.iter().cloned()).collect(),
            Self::Top => top().collect(),
            Self::Children => known.to_vec(),
            Self::Names(names) => names.clone(),
        }
    }
}

/// One section of an assembled prompt, in assembled order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSectionInfo {
    pub id: String,
    pub band: Band,
    /// Whose text stands in the prompt.
    pub owner: Origin,
    /// Whose text this replaced, when it is a replacement or a selected
    /// variant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<Origin>,
    /// Replacements that lost to this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadowed: Vec<Origin>,
    /// The variants offered for this section.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offered: Vec<String>,
    pub bytes: u64,
    /// Lowercase hex SHA-256 of the section's text.
    pub sha256: String,
    /// Why the section is not in the prompt: removed, empty, over its cap,
    /// dropped over the total, a builder that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted: Option<String>,
}

/// One band of an assembled prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandInfo {
    pub band: Band,
    pub bytes: u64,
    pub cached: bool,
    pub sha256: String,
}

/// Two plugins that both claimed one section for a shared scope. Neither
/// change applied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptConflict {
    pub section: String,
    pub owners: Vec<String>,
    pub scope: Vec<String>,
}

/// A field of an agent definition another owner patched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPatchInfo {
    pub agent: String,
    pub field: String,
    pub patched_by: String,
}

/// What changed in the prompt against the last session of the same config
/// (plugins 16.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PromptChange {
    /// A core section's text is not the built-in text and not what the
    /// last session had.
    CoreChanged {
        section: String,
        owner: String,
        /// A unified diff from the last text to this one.
        diff: String,
    },
    /// A core section is no longer in the prompt.
    CoreRemoved { section: String },
    /// A section that the last session did not have.
    Added { section: String, owner: String },
    /// A section of the last session that is gone.
    Gone { section: String, owner: String },
    /// A section whose text now comes from another owner.
    OwnerChanged {
        section: String,
        from: String,
        to: String,
    },
}

impl PromptChange {
    /// One line for a notice.
    pub fn line(&self) -> String {
        match self {
            Self::CoreChanged { section, owner, .. } => format!("{section} changed by {owner}"),
            Self::CoreRemoved { section } => format!("{section} removed"),
            Self::Added { section, owner } => format!("{section} added by {owner}"),
            Self::Gone { section, owner } => format!("{section} of {owner} gone"),
            Self::OwnerChanged { section, from, to } => {
                format!("{section} now from {to}, was {from}")
            }
        }
    }
}

/// Where the prompt of a report comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotFrom {
    /// Assembled for the report: the session has not sent its prompt yet, or
    /// the report is of another agent's.
    AssembledNow,
    /// The prompt the session assembled and sends.
    SessionStart,
    /// The prompt a resumed session replays from its log.
    ResumedSnapshot,
}

/// The assembled prompt, as `GetPrompt` and `/prompt` show it (plugins
/// 16.7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptReport {
    /// The agent the prompt is for: a child agent's, or the one a top-level
    /// session runs as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub shape: Shape,
    pub sections: Vec<PromptSectionInfo>,
    pub bands: Vec<BandInfo>,
    pub total_bytes: u64,
    /// `total_bytes / 4`, an estimate.
    pub est_tokens: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<PromptConflict>,
    /// Sections dropped to bring the prompt under its total.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_patches: Vec<AgentPatchInfo>,
    pub snapshot_from: SnapshotFrom,
    /// Against the last session of the same config.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<PromptChange>,
    /// The text of each section in the prompt, by id, for a client that
    /// expands a row.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub texts: Vec<SectionText>,
}

/// The text one section put in the prompt, before any wrapper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionText {
    pub id: String,
    pub text: String,
}

/// One system block of a snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotBlock {
    pub band: Band,
    pub text: String,
    pub cache: bool,
}

/// The prompt a session assembled, kept with it so a resume, also after a
/// daemon restart, sends the same bytes until `/reload` or a compaction
/// assembles it again (plugins 16.4, A4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSnapshot {
    pub shape: Shape,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub blocks: Vec<SnapshotBlock>,
    pub sections: Vec<PromptSectionInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<PromptConflict>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<String>,
    /// The enabled plugins that had a say in the prompt when it was
    /// assembled: those that declare sections or a replacement. A resume
    /// compares them with the plugins it would load now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub texts: Vec<SectionText>,
    /// The core sections whose built-in copy stood in at this assembly
    /// because the runtime's `prompt` component's builder failed, each with
    /// why. The session's clients hear of each once per assembly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
}

impl PromptSnapshot {
    /// A short string that differs whenever the snapshot's text does: the
    /// sections' hashes and the blocks' lengths. The blocks are made of the
    /// sections, so this tells two snapshots apart without comparing their
    /// text.
    pub fn fingerprint(&self) -> String {
        let mut out = format!("{:?}/{:?}/", self.shape, self.agent);
        for section in &self.sections {
            out.push_str(&section.id);
            out.push(':');
            out.push_str(&section.sha256);
            if section.omitted.is_some() {
                out.push('-');
            }
            out.push(';');
        }
        for block in &self.blocks {
            out.push_str(&format!("{}:{};", block.band.as_str(), block.text.len()));
        }
        out
    }

    /// The bytes of every block.
    pub fn total_bytes(&self) -> u64 {
        self.blocks.iter().map(|b| b.text.len() as u64).sum()
    }
}

/// Why a session's prompt was assembled again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpochReason {
    Reload,
    Compaction,
    /// A resumed session's client asked for another agent or addition, so
    /// the prompt it kept could not be replayed.
    Resume,
}

/// A point where the session's prompt and tool list were assembled again:
/// the requests before it ran under another prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptEpoch {
    /// How many messages the transcript held when it happened.
    pub at_message: usize,
    pub reason: EpochReason,
}

/// What the session's `init` event says of the prompt: enough for a
/// headless caller to tell that a plugin changed it between runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptInit {
    pub bands: Vec<BandInfo>,
    pub sections: Vec<InitSection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<PromptChange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitSection {
    pub id: String,
    pub owner: String,
    pub sha256: String,
}

/// An owner as one word: `builtin`, `plugin:<name>`, `user`, `project`,
/// `session`.
pub fn owner_word(origin: &Origin) -> String {
    use crate::registry::Layer;
    match (&origin.layer, &origin.plugin) {
        (_, Some(plugin)) => format!("plugin:{plugin}"),
        (Layer::Builtin, None) => "builtin".to_string(),
        (Layer::Plugin, None) => "plugin".to_string(),
        (Layer::User, None) => "user".to_string(),
        (Layer::Project, None) => "project".to_string(),
        (Layer::Injected, None) => "injected".to_string(),
        (Layer::Session, None) => "session".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_scope_reads_its_words_and_lists() {
        assert_eq!(AgentScope::parse(&json!("*")).unwrap(), AgentScope::All);
        let top = AgentScope::parse(&json!("top")).unwrap();
        assert!(top.covers(Shape::TopLevel, None));
        assert!(!top.covers(Shape::Child, Some("explore")));
        let kids = AgentScope::parse(&json!("children")).unwrap();
        assert!(kids.covers(Shape::Child, Some("explore")));
        assert!(!kids.covers(Shape::TopLevel, None));
        let named = AgentScope::parse(&json!(["explore"])).unwrap();
        assert!(named.covers(Shape::Child, Some("explore")));
        assert!(!named.covers(Shape::Child, Some("writer")));
        assert!(AgentScope::parse(&json!("everyone")).is_err());
        assert!(AgentScope::parse(&json!([1])).is_err());
    }

    #[test]
    fn a_scope_expands_to_its_members() {
        let known = vec!["explore".to_string(), "writer".to_string()];
        assert_eq!(
            AgentScope::All.members(&known),
            ["top", "explore", "writer"]
        );
        assert_eq!(AgentScope::Children.members(&known), ["explore", "writer"]);
        assert_eq!(AgentScope::Top.members(&known), ["top"]);
    }
}
