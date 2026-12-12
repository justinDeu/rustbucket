//! The session options of `rb.opt` (`spawn`, `compaction`, `dirs`, `inject`,
//! `tools`), kept as the explicit patches the files wrote: a field no file
//! set keeps the host's value.
use super::LuaHost;
use rb_lua::config::CollectedConfig;
use rb_schema::config::{DirectoryOptions, SpawnOptions, patched};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Default)]
struct Overrides(BTreeMap<String, Value>);

impl LuaHost {
    pub(super) fn apply_session_options(&self, config: &CollectedConfig) {
        let mut options = self
            .lua
            .app_data_ref::<Overrides>()
            .map(|v| v.clone())
            .unwrap_or_default();
        for patch in &config.patches {
            if matches!(
                patch.path.as_str(),
                "spawn"
                    | "compaction"
                    | "snapshots"
                    | "dirs"
                    | "inject"
                    | "tools"
                    | "shell"
                    | "update"
                    | "swap"
            ) {
                let before = options.0.entry(patch.path.clone()).or_insert(Value::Null);
                *before = patched(before, &patch.value);
            }
        }
        self.lua.set_app_data(options);
    }

    fn session_patch(&self, name: &str) -> Value {
        self.lua
            .app_data_ref::<Overrides>()
            .and_then(|o| o.0.get(name).cloned())
            .unwrap_or_else(|| serde_json::json!({}))
    }

    pub fn configured_spawn(&self, fallback: SpawnOptions) -> SpawnOptions {
        let mut options: SpawnOptions =
            rb_schema::config::patch_typed(&fallback, &self.session_patch("spawn"))
                .expect("validated spawn patch");
        // The environment wins over the files.
        if let Ok(value) = std::env::var("RUSTBUCKET_MAX_CONCURRENT_SPAWNS")
            && let Ok(value) = value.parse::<usize>()
        {
            options.max_concurrent = value.max(1);
        }
        if let Ok(value) = std::env::var("RUSTBUCKET_MAX_SPAWN_DEPTH")
            && let Ok(value) = value.parse::<u8>()
        {
            options.max_depth = value as usize;
        }
        options
    }

    /// `rb.opt.update` as this VM's files set it. The daemon reads it from
    /// its own VM, which loads the user's `init.lua` and no project's.
    pub fn configured_update(&self) -> rb_schema::config::UpdateOptions {
        rb_schema::config::patch_typed(
            &rb_schema::config::UpdateOptions::default(),
            &self.session_patch("update"),
        )
        .expect("validated update patch")
    }

    /// `rb.opt.swap` as this VM's files set it.
    pub fn configured_swap(&self) -> rb_schema::config::SwapOptions {
        rb_schema::config::patch_typed(
            &rb_schema::config::SwapOptions::default(),
            &self.session_patch("swap"),
        )
        .expect("validated swap patch")
    }

    pub fn configured_dirs(&self, fallback: Vec<String>) -> Vec<String> {
        rb_schema::config::patch_typed(
            &DirectoryOptions { add: fallback },
            &self.session_patch("dirs"),
        )
        .expect("validated directory patch")
        .add
    }

    pub fn configured_compaction(
        &self,
        mut fallback: crate::config::CompactionConfig,
    ) -> crate::config::CompactionConfig {
        let p = self.session_patch("compaction");
        if let Some(v) = p.get("enabled") {
            fallback.enabled = v.as_bool().unwrap();
        }
        if let Some(v) = p.get("threshold") {
            let v = v.as_f64().unwrap();
            fallback.threshold = (if v > 1.0 { v / 100.0 } else { v }) as f32;
        }
        if let Some(v) = p.get("keep_recent_tokens") {
            fallback.keep_recent_tokens = v.as_u64().unwrap() as u32;
        }
        if let Some(v) = p.get("model") {
            fallback.model = v.as_str().map(str::to_owned);
        }
        // The tuning knobs read through the typed object, so a field the
        // patch leaves out keeps its default and nested objects merge.
        let typed: rb_schema::config::CompactionOptions =
            rb_schema::config::patch_typed(&Default::default(), &p)
                .expect("validated compaction patch");
        fallback.limits = rb_agent::context::compact::CompactionLimits::from_options(&typed);
        fallback
    }

    /// The snapshot settings of `rb.opt.snapshots`, over the host's
    /// baseline.
    pub fn configured_snapshots(
        &self,
        fallback: rb_schema::config::SnapshotsOptions,
    ) -> rb_schema::config::SnapshotsOptions {
        rb_schema::config::patch_typed(&fallback, &self.session_patch("snapshots"))
            .expect("validated snapshots patch")
    }

    /// The limits `rb.opt.tools` sets for the session's tools. A field no
    /// config set keeps the tool's own default.
    pub fn configured_tool_limits(&self) -> rb_tools::limits::ToolLimits {
        let typed = self.tools_patch();
        rb_tools::limits::ToolLimits::from_options(&typed)
    }

    /// Whether the session's tool list holds the model's `ask` tool
    /// (`rb.opt.tools.ask.enabled`, on unless a config turns it off).
    pub fn ask_tool_enabled(&self) -> bool {
        self.tools_patch().ask.enabled
    }

    /// The user or trusted project must opt into the external search API.
    pub fn web_search_enabled(&self) -> bool {
        self.tools_patch().web_search.enabled
    }

    /// The tools patch over the defaults, with `max_result_chars` unset.
    fn tools_patch(&self) -> rb_schema::config::ToolOptions {
        rb_schema::config::patch_typed(
            &rb_schema::config::ToolOptions::with_max_result_chars(0),
            &self.session_patch("tools"),
        )
        .expect("validated tools patch")
    }

    /// Names `rb.opt.shell.env_passthrough` lets through to shell commands,
    /// beyond the fixed list.
    pub fn configured_shell_env_passthrough(&self) -> Vec<String> {
        let typed: rb_schema::config::ShellOptions = rb_schema::config::patch_typed(
            &rb_schema::config::ShellOptions {
                env_passthrough: Vec::new(),
            },
            &self.session_patch("shell"),
        )
        .expect("validated shell patch");
        typed.env_passthrough
    }

    pub fn configured_inject(
        &self,
        mut fallback: crate::config::InjectConfig,
    ) -> crate::config::InjectConfig {
        let p = self.session_patch("inject");
        if let Some(v) = p.get("max_note_chars") {
            fallback.settings.max_note_chars = v.as_u64().unwrap() as usize;
        }
        if let Some(v) = p.get("max_call_chars") {
            fallback.settings.max_call_chars = v.as_u64().unwrap() as usize;
        }
        if let Some(v) = p.get("max_wakes_per_hour") {
            fallback.max_wakes_per_hour = v.as_u64().unwrap() as u32;
        }
        if let Some(v) = p.get("wake_clients") {
            fallback.wake_clients = serde_json::from_value(v.clone()).unwrap();
        }
        fallback
    }
}
