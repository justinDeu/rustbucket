//! Shared configuration patch mechanics. Defaults belong to the composing host;
//! an ordered patch log, not a default-filled snapshot, crosses layer boundaries.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigHost {
    Daemon,
    Session,
    Ui,
}

/// Authority is independent of precedence. Never infer user authority from a
/// patch's position in the log or from the path of a required module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigAuthority {
    Host,
    User,
    Project,
    Plugin(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOrigin {
    pub authority: ConfigAuthority,
    pub layer: String,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfigPatch {
    pub path: String,
    pub value: Value,
    pub origin: ConfigOrigin,
}

/// Deep object merge; arrays (including empty arrays) and null replace. Null is
/// an explicit clear, not removal of the patch. The typed decoder determines
/// which fields may be cleared. Validate the candidate before committing it.
pub fn patched(current: &Value, patch: &Value) -> Value {
    match (current, patch) {
        (Value::Object(current), Value::Object(patch)) => {
            let mut result = current.clone();
            for (key, value) in patch {
                result.insert(
                    key.clone(),
                    patched(current.get(key).unwrap_or(&Value::Null), value),
                );
            }
            Value::Object(result)
        }
        (_, patch) => patch.clone(),
    }
}

/// Strictly decode a candidate before changing the effective object. Callers
/// retain the original patch separately for precedence/provenance replay.
pub fn patch_typed<T>(current: &T, patch: &Value) -> Result<T, serde_json::Error>
where
    T: Serialize + serde::de::DeserializeOwned,
{
    serde_json::from_value(patched(&serde_json::to_value(current)?, patch))
}

macro_rules! object {
    ($name:ident { $($field:ident : $ty:ty),* $(,)? }) => {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $name { $(pub $field: $ty),* }
    };
}

object!(ModelRegistryOptions { path: Option<String>, url: Option<String>, fetch: bool });
/// A model and its effort can be overridden independently.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRoute {
    pub model: Option<String>,
    pub effort: Option<crate::model::ReasoningEffort>,
}

object!(ModelOptions {
    aliases: BTreeMap<String, ModelRoute>, agents: BTreeMap<String, ModelRoute>,
    child: ModelRoute, cross_provider: bool, delegation: String,
    provider: String, default: Option<String>, small: Option<String>,
    reasoning_effort: String, max_output_tokens: Option<u32>, registry: ModelRegistryOptions
});
object!(TransportOptions {
    max_retries: u32,
    max_retry_delay_secs: Option<u64>,
    stream_idle_timeout_secs: u64
});
object!(SpawnOptions {
    max_concurrent: usize,
    max_depth: usize,
    max_requests: usize,
    max_live: usize,
    max_worktrees: usize,
    fork_max_context: f64,
    isolation: SpawnIsolationOptions
});

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            max_concurrent: 5,
            max_depth: 3,
            max_requests: 100,
            max_live: 8,
            max_worktrees: 4,
            fork_max_context: 0.6,
            isolation: SpawnIsolationOptions::default(),
        }
    }
}

// What an isolated child's workspace copy starts with
// (`rb.opt.spawn.isolation`). The ignored build directories are copied into
// the copy with reflinks when the filesystem makes them cheap; without
// reflink support nothing is copied and the child builds from scratch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpawnIsolationOptions {
    pub copy: Vec<String>,
    /// Let spawn create branches in the user's Git repository.
    pub project_worktrees: bool,
}

impl Default for SpawnIsolationOptions {
    fn default() -> Self {
        Self {
            copy: vec!["target/".to_string(), "node_modules/".to_string()],
            project_worktrees: false,
        }
    }
}
object!(ToolOptions {
    max_result_chars: usize,
    disabled: Vec<String>,
    ask: crate::config_tools::AskOptions,
    web_search: crate::config_tools::WebSearchOptions,
    read_file: crate::config_tools::ReadFileOptions,
    use_skill: crate::config_tools::UseSkillOptions
});
object!(ShellOptions { env_passthrough: Vec<String> });
object!(SnapshotsOptions {
    enabled: bool,
    exclude: Vec<String>,
    max_files: u64,
    max_bytes: u64
});

impl Default for SnapshotsOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            exclude: Vec::new(),
            max_files: 20_000,
            max_bytes: 500 * 1024 * 1024,
        }
    }
}
object!(CompactionOptions {
    enabled: bool,
    threshold: f64,
    keep_recent_tokens: u32,
    model: Option<String>,
    prune_output_chars: usize,
    tool_input_chars: usize,
    latest_request_chars: usize,
    summary_max_tokens: u32,
    output_reserve_tokens: u32,
    clear: crate::config_compaction::ClearOptions
});

impl Default for CompactionOptions {
    fn default() -> Self {
        use crate::config_compaction as k;
        Self {
            enabled: true,
            threshold: 0.85,
            keep_recent_tokens: 20_000,
            model: None,
            prune_output_chars: k::PRUNE_OUTPUT_CHARS.default_usize(),
            tool_input_chars: k::TOOL_INPUT_CHARS.default_usize(),
            latest_request_chars: k::LATEST_REQUEST_CHARS.default_usize(),
            summary_max_tokens: k::SUMMARY_MAX_TOKENS.default_u32(),
            output_reserve_tokens: k::OUTPUT_RESERVE_TOKENS.default_u32(),
            clear: Default::default(),
        }
    }
}

impl CompactionOptions {
    /// Range checks of the tuning knobs. The threshold has its own checks.
    pub fn check_tuning(&self) -> Result<(), String> {
        use crate::config_compaction as k;
        k::PRUNE_OUTPUT_CHARS.check(
            "compaction.prune_output_chars",
            self.prune_output_chars as u64,
        )?;
        k::TOOL_INPUT_CHARS.check("compaction.tool_input_chars", self.tool_input_chars as u64)?;
        k::LATEST_REQUEST_CHARS.check(
            "compaction.latest_request_chars",
            self.latest_request_chars as u64,
        )?;
        k::SUMMARY_MAX_TOKENS.check(
            "compaction.summary_max_tokens",
            self.summary_max_tokens.into(),
        )?;
        k::OUTPUT_RESERVE_TOKENS.check(
            "compaction.output_reserve_tokens",
            self.output_reserve_tokens.into(),
        )?;
        self.clear.check()
    }
}
object!(TurnOptions {
    max_continuations: u32
});
object!(DirectoryOptions { add: Vec<String> });

// `rb.opt.update`: the daemon's update check. The daemon reads it from the
// user's own config only: the update source and policy are per machine.
object!(UpdateOptions {
    interval: UpdateInterval,
    apply: String,
    idle: u64
});

impl Default for UpdateOptions {
    fn default() -> Self {
        Self {
            interval: UpdateInterval::Seconds(24 * 3600),
            apply: "stage".into(),
            idle: 120,
        }
    }
}

/// How often the daemon checks for an update: seconds, or `false` for never.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UpdateInterval {
    Seconds(u64),
    Enabled(bool),
}

impl UpdateInterval {
    /// The interval, `None` when checks are off.
    pub fn every(self) -> Option<std::time::Duration> {
        match self {
            Self::Seconds(seconds) => Some(std::time::Duration::from_secs(seconds)),
            Self::Enabled(_) => None,
        }
    }
}

// `rb.opt.swap`: how a daemon swap reports what it waits for.
object!(SwapOptions { tick: u64 });

impl Default for SwapOptions {
    fn default() -> Self {
        Self { tick: 30 }
    }
}
object!(InjectOptions { max_note_chars: usize, max_call_chars: usize, max_wakes_per_hour: usize, wake_clients: Vec<String> });
object!(NamedOptions { name: String });
object!(MouseOptions { enabled: bool });
object!(PanelOptions { default_hidden: Vec<String> });
object!(KeyBinding { mode: String, key: String, action: String, context: Option<String> });
object!(DisabledKey {
    mode: String,
    key: String
});
object!(KeymapOptions { bindings: Vec<KeyBinding>, disabled: Vec<DisabledKey>, replace_all: bool });
object!(McpServeOptions { tools: Option<Vec<String>> });
object!(PromptInstructionOptions {
    max_file_bytes: usize,
    max_total_bytes: usize
});
object!(PromptEnvOptions {
    git: bool,
    date: bool,
    platform: bool
});
object!(PromptOptions {
    enabled: bool,
    instructions: PromptInstructionOptions,
    env: PromptEnvOptions,
    max_total_bytes: Option<usize>,
    instruction_files: Vec<String>,
    global_instruction_file: String,
    r#use: BTreeMap<String, String>,
    owner: BTreeMap<String, String>,
    remove: Vec<String>
});
object!(PluginOptions { enabled: BTreeMap<String, bool>, options: BTreeMap<String, Value> });
pub type Claims = BTreeMap<String, String>;

/// Consumer-specific schemas remain typed. In particular permission modes must
/// still use the existing grant-aware parser, and server entries the MCP parser.
/// Hosts must register validators for these types in every VM, even where a
/// namespace is not consumed. `Value` with an always-successful validator is not
/// a valid implementation of that contract.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpOptions<S> {
    pub startup_timeout_ms: u64,
    pub call_idle_timeout_ms: u64,
    pub connect_wait_ms: u64,
    pub name_cap: usize,
    pub serve: McpServeOptions,
    pub servers: BTreeMap<String, S>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiOptions<D> {
    pub theme: NamedOptions,
    pub layout: NamedOptions,
    pub mouse: MouseOptions,
    pub panels: PanelOptions,
    pub keymaps: KeymapOptions,
    pub dictation: D,
    #[serde(default)]
    pub timing: crate::config_ui::UiTimingOptions,
    #[serde(default)]
    pub key_hints: crate::config_ui::KeyHintsOptions,
}

/// Credential-free runtime configuration. Bootstrap directories remain outside
/// this type. Defaults must come from existing consumers, not Rust's zero/empty
/// defaults. P/S/D are the owning hosts' validated permission/server/dictation
/// data shapes; this crate must not depend upward on those consumers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectiveConfig<P, S, D> {
    pub models: ModelOptions,
    pub transport: TransportOptions,
    pub spawn: SpawnOptions,
    pub tools: ToolOptions,
    pub shell: ShellOptions,
    pub compaction: CompactionOptions,
    pub snapshots: SnapshotsOptions,
    pub turn: TurnOptions,
    pub dirs: DirectoryOptions,
    pub inject: InjectOptions,
    pub permissions: P,
    pub mcp: McpOptions<S>,
    pub prompt: PromptOptions,
    pub plugins: PluginOptions,
    pub claims: Claims,
    pub ui: UiOptions<D>,
}

impl<P, S, D> EffectiveConfig<P, S, D> {
    /// Checks shared semantic constraints. Consumers validate identifiers and
    /// their delegated schemas separately, before applying anything.
    pub fn validate(&self) -> Result<(), String> {
        self.ui.timing.validate()?;
        self.ui.key_hints.validate()?;
        if self.models.provider.trim().is_empty() {
            return Err("models.provider must not be empty".into());
        }
        if !self.compaction.threshold.is_finite()
            || self.compaction.threshold <= 0.0
            || self.compaction.threshold > 100.0
        {
            return Err(
                "compaction.threshold must be in (0, 1] or a percentage through 100".into(),
            );
        }
        self.compaction.check_tuning()?;
        if self.snapshots.max_files == 0 || self.snapshots.max_bytes < 1024 {
            return Err("snapshots requires max_files >= 1 and max_bytes >= 1024".into());
        }
        self.tools.check()?;
        if !(32..=128).contains(&self.mcp.name_cap) {
            return Err("mcp.name_cap must be between 32 and 128".into());
        }
        if self.prompt.max_total_bytes == Some(0) {
            return Err("prompt.max_total_bytes must be positive".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deep_patch_preserves_defaults_replaces_lists_and_clears_optional() {
        let current = json!({"nested":{"a":1,"b":2},"list":[1],"optional":"x"});
        assert_eq!(
            patched(
                &current,
                &json!({"nested":{"a":3},"list":[],"optional":null})
            ),
            json!({"nested":{"a":3,"b":2},"list":[],"optional":null})
        );
        assert_eq!(current["nested"]["a"], 1);
    }

    #[test]
    fn typed_patch_is_atomic_and_rejects_unknown_fields() {
        let before = TransportOptions {
            max_retries: 3,
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: 90,
        };
        assert!(
            patch_typed::<TransportOptions>(&before, &json!({"max_retries":4,"typo":1})).is_err()
        );
        assert_eq!(before.max_retries, 3);
        let after = patch_typed(&before, &json!({"max_retries":4})).unwrap();
        assert_eq!(after.stream_idle_timeout_secs, 90);
        assert_eq!(after.max_retries, 4);
        assert!(patch_typed::<TransportOptions>(&before, &json!({"max_retries":null})).is_err());
    }
}
