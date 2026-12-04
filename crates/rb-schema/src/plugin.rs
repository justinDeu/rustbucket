//! The plugin set as the daemon reports it: one [`PluginInfo`] per plugin
//! found, enabled or not, and the diagnostics that say what went wrong
//! (plugins 2.2 and 9.1). Provisional tier: the shapes may still change.

use crate::registry::Layer;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;

/// Where a plugin was found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginOrigin {
    /// The harness's own Lua, embedded in the binary from `runtime/`, as
    /// Neovim's `$VIMRUNTIME`. It always loads, no spec names it, and
    /// `rb.opt.<name>` holds its options. It is in the set a client builds
    /// its UI from and in no listing of plugins.
    Runtime,
    /// An optional plugin embedded in the binary from `plugins/`. It loads
    /// when a spec names it.
    Bundled,
    /// In the plugin store, at the revision the lockfile names.
    Installed { rev: String },
    /// `<config>/plugins/<name>/`.
    User,
    /// `.rustbucket/plugins/<name>/` of a trusted workspace. `dir` is the `.rustbucket`
    /// directory.
    Project { dir: String },
    /// `--plugin-dir`, an `OpenSession` `plugin_dirs` entry, or an injected
    /// layer.
    Session,
}

impl PluginOrigin {
    /// Whether the plugin is part of the runtime.
    pub fn is_runtime(&self) -> bool {
        matches!(self, Self::Runtime)
    }

    /// The word `/plugins` and `rb.rtp.list` use.
    pub fn word(&self) -> &'static str {
        match self {
            Self::Runtime => "runtime",
            Self::Bundled => "bundled",
            Self::Installed { .. } => "installed",
            Self::User => "user",
            Self::Project { .. } => "project",
            Self::Session => "session",
        }
    }

    /// The registry layer the plugin's own diagnostics belong to.
    pub fn layer(&self) -> Layer {
        match self {
            Self::Runtime | Self::Bundled | Self::Installed { .. } => Layer::Plugin,
            Self::User => Layer::User,
            Self::Project { .. } => Layer::Project,
            Self::Session => Layer::Session,
        }
    }
}

/// Which VMs a plugin has code for, inferred from its directories.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Halves {
    /// `plugin/*.lua` or `after/plugin/*.lua`.
    #[serde(default)]
    pub session: bool,
    /// `service/*.lua` or `after/service/*.lua`.
    #[serde(default)]
    pub daemon: bool,
    /// `ui/*.lua` or `after/ui/*.lua`.
    #[serde(default)]
    pub ui: bool,
}

/// What a capability lets a plugin reach: nothing, anything, or a list of
/// paths, hosts, programs or variable names. On the wire and in the
/// manifest: `false`, `true` or an array.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Access {
    #[default]
    None,
    Any,
    Only(Vec<String>),
}

impl Access {
    /// Whether nothing is allowed.
    pub fn is_none(&self) -> bool {
        matches!(self, Access::None)
    }
}

impl Serialize for Access {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Access::None => serializer.serialize_bool(false),
            Access::Any => serializer.serialize_bool(true),
            Access::Only(names) => names.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Access {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Flag(bool),
            Names(Vec<String>),
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Flag(false) => Access::None,
            Wire::Flag(true) => Access::Any,
            Wire::Names(names) if names.is_empty() => Access::None,
            Wire::Names(names) => Access::Only(names),
        })
    }
}

/// File access, read and write apart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsAccess {
    #[serde(default)]
    pub read: Access,
    #[serde(default)]
    pub write: Access,
}

/// What a plugin's code may reach (plugins 6.3).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    #[serde(default)]
    pub fs: FsAccess,
    #[serde(default)]
    pub process: Access,
    #[serde(default)]
    pub net: Access,
    #[serde(default)]
    pub model: bool,
    #[serde(default)]
    pub ask: bool,
    #[serde(default)]
    pub env: Access,
}

/// The grants of plugins 6.4. The serde names are the manifest keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantKind {
    PromptReplace,
    AgentPatch,
    ToolReplace,
    ToolResultReplace,
    CompactSummary,
    PermissionAllow,
    SpawnBackend,
    ExecWrap,
    Wake,
    TurnContinue,
    UiControl,
    UiReplace,
}

impl GrantKind {
    pub const ALL: [GrantKind; 12] = [
        GrantKind::PromptReplace,
        GrantKind::AgentPatch,
        GrantKind::ToolReplace,
        GrantKind::ToolResultReplace,
        GrantKind::CompactSummary,
        GrantKind::PermissionAllow,
        GrantKind::SpawnBackend,
        GrantKind::ExecWrap,
        GrantKind::Wake,
        GrantKind::TurnContinue,
        GrantKind::UiControl,
        GrantKind::UiReplace,
    ];

    /// The manifest key.
    pub fn key(self) -> &'static str {
        match self {
            Self::PromptReplace => "prompt_replace",
            Self::AgentPatch => "agent_patch",
            Self::ToolReplace => "tool_replace",
            Self::ToolResultReplace => "tool_result_replace",
            Self::CompactSummary => "compact_summary",
            Self::PermissionAllow => "permission_allow",
            Self::SpawnBackend => "spawn_backend",
            Self::ExecWrap => "exec_wrap",
            Self::Wake => "wake",
            Self::TurnContinue => "turn_continue",
            Self::UiControl => "ui_control",
            Self::UiReplace => "ui_replace",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.key() == key)
    }

    /// What the grant lets a plugin do, in words a question shows the user
    /// (plugins 6.4). A grant that takes ids applies to the ids it names.
    pub fn describe(self) -> &'static str {
        match self {
            Self::PromptReplace => {
                "replace or remove these system prompt sections with fixed text from its prompts/ files"
            }
            Self::AgentPatch => "change or remove these agents, which another owner registered",
            Self::ToolReplace => {
                "register a tool in place of the built-in or another owner's tool of this name"
            }
            Self::ToolResultReplace => {
                "answer calls of these tools with its own result, or replace their output"
            }
            Self::CompactSummary => {
                "write the summary that replaces the conversation when it is compacted"
            }
            Self::PermissionAllow => {
                "loosen the permission policy: allow rules, other owners' tags, edits of other owners' modes"
            }
            Self::SpawnBackend => "run child agents through its own backend, as the default",
            Self::ExecWrap => "wrap every process the session starts",
            Self::Wake => "start a turn in an idle session",
            Self::TurnContinue => "make a finished turn go on",
            Self::UiControl => "in the terminal: approve tool calls, answer questions, type as you",
            Self::UiReplace => {
                "replace these panels, renderers, layouts, keys, commands or themes of another owner"
            }
        }
    }

    /// Whether the grant names ids (a list in the manifest) or is a switch.
    pub fn takes_ids(self) -> bool {
        matches!(
            self,
            Self::PromptReplace
                | Self::AgentPatch
                | Self::ToolReplace
                | Self::ToolResultReplace
                | Self::UiReplace
        )
    }
}

/// Where a grant stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantStatus {
    /// The user approved it.
    Approved,
    /// A bundled plugin: enabling it approves what it declares.
    Implicit,
    /// Asked for and not answered. The plugin loads without the authority.
    Pending,
    /// Refused, or lost a claim to another plugin.
    Refused,
}

/// One grant a plugin asks for, per id when the grant takes ids.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantState {
    pub grant: GrantKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub state: GrantStatus,
}

/// Limits the user sets per plugin (plugins 3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLimits {
    /// The ceiling of a hook's `timeout_ms`. Default 60000, at most 600000.
    pub hook_timeout_max_ms: u64,
}

impl Default for PluginLimits {
    fn default() -> Self {
        Self {
            hook_timeout_max_ms: DEFAULT_HOOK_TIMEOUT_MAX_MS,
        }
    }
}

pub const DEFAULT_HOOK_TIMEOUT_MAX_MS: u64 = 60_000;
pub const HOOK_TIMEOUT_CEILING_MS: u64 = 600_000;

/// A replace or patch a plugin made on another owner's entry (plugins 6.4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideInfo {
    pub registry: String,
    pub id: String,
    pub previous_owner: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

/// The step a diagnostic came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Resolve,
    Load,
    Setup,
    Freeze,
    Callback,
    Health,
    Install,
}

/// Something wrong with a plugin, or with the user's or the project's own
/// files (plugins 9.1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDiagnostic {
    /// `None` for the user's or the project's own files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    pub layer: Layer,
    pub severity: Severity,
    pub phase: Phase,
    /// A chunk name, such as `user:init.lua`, or a file in the plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// `tool.call`, `command:review`, `tool:web_search`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    pub message: String,
    /// Repeats folded into this entry.
    #[serde(default = "one")]
    pub count: u32,
    /// RFC 3339.
    pub first_at: String,
}

fn one() -> u32 {
    1
}

impl PluginDiagnostic {
    /// A diagnostic of `phase` with a message, seen once at `first_at`.
    pub fn new(
        plugin: Option<&str>,
        layer: Layer,
        severity: Severity,
        phase: Phase,
        message: impl Into<String>,
        first_at: &str,
    ) -> Self {
        Self {
            plugin: plugin.map(str::to_string),
            layer,
            severity,
            phase,
            file: None,
            line: None,
            event: None,
            message: message.into(),
            count: 1,
            first_at: first_at.to_string(),
        }
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }
}

/// A key binding a plugin brings: a default of its manifest (`keys`), or one
/// a spec entry of the user's or the project's files sets in its place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginKey {
    pub mode: String,
    pub key: String,
    /// An action name or a `/command`. Empty when the binding is a Lua
    /// function, which only the VM that evaluated the spec holds.
    #[serde(default)]
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// `user`, `project` or `project-local` for a spec key: the rank it binds
    /// at. `None` for a manifest default, which binds at the plugin's rank.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// The binding calls a Lua function of the spec.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub function: bool,
}

/// A session's project config as its UI runs it: the project root, and the
/// text of each `.rustbucket/` Lua file the session ran, from the bytes the trust
/// check hashed. The UI runs these and never reads the files again.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub root: String,
    /// Whether the user trusts the project. The UI gets a project config
    /// only from a trusted one, so this is true; it stays for clients that
    /// read it.
    pub trusted: bool,
    /// By absolute path: `.rustbucket/init.lua`, `.rustbucket/after/init.lua`, `.rustbucket/lua/**`
    /// and `.rustbucket/init.local.lua`.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
}

/// One plugin of the resolved set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub origin: PluginOrigin,
    /// A path, or `bundled:<name>`.
    pub root: String,
    /// SHA-256 over the sorted paths and contents of the plugin's files.
    /// Installed, project and session plugins only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_hash: Option<String>,
    #[serde(default)]
    pub halves: Halves,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    #[serde(default)]
    pub depends: BTreeMap<String, String>,
    #[serde(default)]
    pub capabilities: Capabilities,
    #[serde(default)]
    pub grants: Vec<GrantState>,
    /// `prompt.sections` of the manifest.
    #[serde(default)]
    pub sections: Vec<String>,
    /// Roots of the lower copies this plugin replaced.
    #[serde(default)]
    pub shadowed: Vec<String>,
    #[serde(default)]
    pub overrides: Vec<OverrideInfo>,
    /// The options merged for this scope. Keys marked `sensitive` are left
    /// out.
    #[serde(default)]
    pub opts: Value,
    /// The dotted paths of the options that hold a function
    /// (`templates.substitutions.date`, a list element as `[2]`). `opts`
    /// leaves them out: a function lives in the VM that ran the spec.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fn_opts: Vec<String>,
    /// `opts` before the spec's: the manifest defaults.
    /// A client that evaluates the spec itself starts from these. Null from
    /// older daemons.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub base_opts: Value,
    #[serde(default)]
    pub limits: PluginLimits,
    #[serde(default)]
    pub diagnostics: Vec<PluginDiagnostic>,
    /// The default bindings of the manifest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<PluginKey>,
    /// What the spec put in place of `keys`: `Some([])` for `keys = false`,
    /// a list that replaces the defaults, or `None` to keep them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_keys: Option<Vec<PluginKey>>,
    /// The action and panel ids the manifest declares.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panels: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn access_reads_a_flag_or_a_list() {
        let none: Access = serde_json::from_value(json!(false)).unwrap();
        let any: Access = serde_json::from_value(json!(true)).unwrap();
        let some: Access = serde_json::from_value(json!(["git", "ls"])).unwrap();
        let empty: Access = serde_json::from_value(json!([])).unwrap();
        assert_eq!(none, Access::None);
        assert_eq!(any, Access::Any);
        assert_eq!(some, Access::Only(vec!["git".into(), "ls".into()]));
        assert_eq!(empty, Access::None, "an empty list allows nothing");
        assert_eq!(serde_json::to_value(&some).unwrap(), json!(["git", "ls"]));
        assert_eq!(serde_json::to_value(&any).unwrap(), json!(true));
    }

    #[test]
    fn a_grant_kind_has_one_key_both_ways() {
        for kind in GrantKind::ALL {
            assert_eq!(GrantKind::from_key(kind.key()), Some(kind));
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                json!(kind.key()),
                "serde and key agree"
            );
        }
    }
}
