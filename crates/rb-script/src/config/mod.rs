pub use rb_providers::config as providers;
pub use rb_providers::registration;
pub use rb_tools::workspace::{project_root, project_state_key};
pub mod inject;
pub mod lua_value;
pub use inject::InjectConfig;
pub mod grants;
pub mod migrate;
pub mod trust;
pub use rb_tools::workspace::project_config_dirs;

use anyhow::Result;
use providers::ProviderId;
use rb_agent::context::compact::CompactionSettings;
use rb_schema::model::ReasoningEffort;
use std::env;
use std::path::PathBuf;

/// What `AppConfig::load` read from the environment: the engine's paths and
/// settings, and the daemon's socket and pid file. Only
/// `crates/rustbucket` loads it. A host that embeds the engine builds [`Paths`] and
/// [`Settings`] itself.
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub paths: Paths,
    pub settings: Settings,
    pub socket_path: PathBuf,
    pub pid_path: PathBuf,
}

/// Where the engine reads and writes. Every path is a value, so a host can
/// put each one wherever it wants. [`Paths::new`] is the default layout,
/// everything the engine writes under one data root.
#[derive(Clone, Debug)]
pub struct Paths {
    /// User-authored config (`init.lua`, `lua/`, `skills/`, …). The
    /// engine never writes here. `AppConfig::load` resolves it once from
    /// `RUSTBUCKET_CONFIG_DIR` (then XDG, then `~/.config/rustbucket`), so no
    /// code on the runtime-construction path reads that variable.
    pub config_dir: PathBuf,
    /// Program-managed state: `secrets.json`, `state.json`, the sessions,
    /// the logs.
    pub data_dir: PathBuf,
    /// The sessions: a directory per workspace, in it a directory per
    /// session with the log, the tool output and the plan, and the index.
    /// [`AppConfig::load`] puts it under the data dir unless
    /// `RUSTBUCKET_SESSIONS_DIR` names another directory
    /// ([`resolve_sessions_dir`]).
    pub sessions_dir: PathBuf,
    /// Every secret the program stores: provider logins and keys, MCP logins.
    /// Mode 0600.
    pub secrets_path: PathBuf,
    /// What the program remembers that is not secret: registrations, the
    /// last selection, trust, grant answers, and the answers of cards per
    /// project root.
    pub state_path: PathBuf,
    /// The lock a sign-in in progress holds.
    pub login_lock_path: PathBuf,
    /// Files the program can fetch again: the models.dev registry and the
    /// served model lists. `$RUSTBUCKET_CACHE_DIR`, else
    /// `$XDG_CACHE_HOME/rustbucket`, else `~/.cache/rustbucket` (set by
    /// [`AppConfig::load`]); [`Paths::new`] puts it under the data dir.
    pub cache_dir: PathBuf,
    /// The daemon's log files.
    pub logs_dir: PathBuf,
    /// Where `/export` writes when it is given no path.
    pub exports_dir: PathBuf,
}

impl Paths {
    /// The default layout: everything the engine writes under `data_dir`.
    pub fn new(data_dir: PathBuf, config_dir: PathBuf) -> Self {
        use rb_store::layout::{LOGIN_LOCK_FILE, SECRETS_FILE, STATE_FILE};
        Self {
            sessions_dir: data_dir.join("sessions"),
            secrets_path: data_dir.join(SECRETS_FILE),
            state_path: data_dir.join(STATE_FILE),
            login_lock_path: data_dir.join(LOGIN_LOCK_FILE),
            cache_dir: data_dir.join("cache"),
            logs_dir: data_dir.join("logs"),
            exports_dir: data_dir.join("exports"),
            data_dir,
            config_dir,
        }
    }

    /// The session store these paths name. The first use of it moves sessions
    /// left in the layout before the session directories, with their tool
    /// output and plans, which sat in `tool_outputs/` and `plans/` under the
    /// data directory. Every process that opens the sessions builds its store
    /// here, so whichever runs first moves everything.
    pub fn session_store(&self) -> rb_agent::session::store::SessionStore {
        rb_agent::session::store::SessionStore::new(self.sessions_dir.clone()).with_legacy_dirs(
            rb_agent::session::store::LegacyDirs {
                tool_outputs: Some(self.data_dir.join("tool_outputs")),
                plans: Some(self.data_dir.join("plans")),
            },
        )
    }

    /// The user's `settings.json`: what the UI saves (`rb_schema::settings`).
    pub fn settings_path(&self) -> PathBuf {
        self.config_dir.join(rb_schema::settings::FILE)
    }

    /// Path to the user's global `init.lua`.
    pub fn init_lua_path(&self) -> PathBuf {
        self.config_dir.join("init.lua")
    }

    /// Where skills are discovered: `skills/` in the config dir, and the
    /// project `.rustbucket/skills` layer.
    pub fn skill_roots(&self) -> rb_tools::skills::SkillRoots {
        rb_tools::skills::SkillRoots {
            user: Some(self.config_dir.join("skills")),
            project: true,
            plugins: Vec::new(),
            registered: Vec::new(),
        }
    }

    /// Where the provider logins and the login lock live.
    pub fn auth_paths(&self) -> rb_providers::auth::AuthPaths {
        rb_providers::auth::AuthPaths {
            secrets_path: self.secrets_path.clone(),
            login_lock_path: self.login_lock_path.clone(),
        }
    }
}

/// How the engine behaves: the default provider and model, request limits,
/// compaction, extra workspace directories, and where the model registry
/// comes from. A host builds this itself, from
/// [`Settings::default`] or from `AppConfig::load`.
#[derive(Clone, Debug)]
pub struct Settings {
    pub provider: ProviderId,
    pub model: String,
    /// How many times a model request that failed for a transient reason
    /// (rate limit, overload, server error, dropped connection) is sent
    /// again before the failure is reported. Zero disables retrying.
    pub max_retries: u32,
    /// Upper bound on backoff and provider retry hints. Zero disables retries.
    pub max_retry_delay_secs: Option<u64>,
    /// Seconds a model request may go without receiving any data, before
    /// or during the response stream, until it is abandoned with an error.
    /// Zero waits forever. Defaults to
    /// [`DEFAULT_STREAM_IDLE_TIMEOUT_SECS`].
    pub stream_idle_timeout_secs: u64,
    /// Output-token limit to request from the model, replacing the default
    /// derived from the model registry. Still capped at the model's
    /// documented maximum. `None` uses the registry default.
    pub max_output_tokens: Option<u32>,
    /// Reasoning effort for sessions and agents that set none of their own.
    /// Defaults to [`ReasoningEffort::Medium`].
    pub reasoning_effort: ReasoningEffort,
    /// How many levels of child agents a top-level session may start below
    /// itself: 1 lets its children start none. An agent definition's own
    /// `spawn.max_depth` may lower it further down the tree. Defaults to 3.
    pub max_spawn_depth: u8,
    /// Cap on tool output chars kept verbatim in the transcript; larger
    /// output is truncated and the full text spilled to
    /// `<session directory>/tool_outputs`. Prevents one oversized tool result (e.g.
    /// a wide grep) from ballooning the next provider request past the
    /// context window. Defaults to 30_000, matching Claude Code's Bash
    /// output cap. Zero disables the cap.
    pub max_tool_result_chars: usize,
    /// When and how the conversation is summarized to free context. See
    /// [`CompactionConfig`].
    pub compaction: CompactionConfig,
    /// File snapshots for rewind: one shadow git repository per workspace.
    /// `rb.opt.snapshots` patches these per session.
    pub snapshots: rb_schema::config::SnapshotsOptions,
    /// Directories every session may use besides its working directory, as
    /// absolute paths or `~/...`. Relative entries resolve against the
    /// session's working directory. `rb.opt.dirs.add` replaces the list.
    pub add_dirs: Vec<String>,
    /// Read the models.dev registry from this file and skip the network.
    /// From [`ENV_MODELS_PATH`].
    pub models_path_override: Option<PathBuf>,
    /// Fetch the registry from here. From [`ENV_MODELS_URL`].
    pub models_url: Option<String>,
    /// Whether the registry may be fetched. Off when [`ENV_DISABLE_FETCH`]
    /// is `1` or `true`.
    pub models_fetch_enabled: bool,
}

/// How many levels of child agents a session may start when the config says
/// nothing.
pub const DEFAULT_MAX_SPAWN_DEPTH: u8 = 3;

/// What `AppConfig::load` resolves with no environment variable.
impl Default for Settings {
    fn default() -> Self {
        let provider = "openai-chatgpt";
        Self {
            provider: ProviderId::from_name(provider),
            model: default_model_for_provider(provider),
            max_retries: 3,
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            max_output_tokens: None,
            reasoning_effort: ReasoningEffort::default(),
            max_spawn_depth: DEFAULT_MAX_SPAWN_DEPTH,
            max_tool_result_chars: 30_000,
            compaction: CompactionConfig::default(),
            snapshots: rb_schema::config::SnapshotsOptions::default(),
            add_dirs: Vec::new(),
            models_path_override: None,
            models_url: None,
            models_fetch_enabled: true,
        }
    }
}

impl Settings {
    /// Transport settings for the model request stream. Zero idle seconds
    /// waits forever.
    pub fn stream_options(&self) -> rb_providers::StreamOptions {
        let secs = self.stream_idle_timeout_secs;
        rb_providers::StreamOptions {
            idle_timeout: (secs > 0).then(|| std::time::Duration::from_secs(secs)),
        }
    }

    /// How a driver talks HTTP.
    pub fn http_options(&self) -> rb_providers::HttpOptions {
        rb_providers::HttpOptions {
            stream: self.stream_options(),
            max_retries: self.max_retries,
            max_retry_delay_secs: self.max_retry_delay_secs,
            tls: Default::default(),
        }
    }

    /// Where credentials come from. The keys under `env` in `secrets.json`
    /// are the value of their
    /// variable when the process does not set it, and only for an entry whose
    /// auth reads that variable. No other entry sees them. The file is read
    /// each time, so a key stored since applies without a restart.
    pub fn credential_context(&self, paths: &Paths) -> rb_providers::credential::CredentialContext {
        use rb_providers::credential::Secret;
        rb_providers::credential::CredentialContext {
            oauth_store: std::sync::Arc::new(rb_providers::auth::FileOAuthStore(
                paths.auth_paths(),
            )),
            env_defaults: rb_providers::stored::CredentialsFile::at(&paths.secrets_path)
                .env_keys()
                .into_iter()
                .map(|(var, key)| (var, Secret::new(key)))
                .collect(),
        }
    }

    /// What building a provider needs. `sources` is the engine's cache of
    /// credential sources.
    pub fn build_options(
        &self,
        paths: &Paths,
        sources: &std::sync::Arc<rb_providers::credential::CredentialCache>,
    ) -> rb_providers::build::BuildOptions {
        rb_providers::build::BuildOptions {
            credentials: self.credential_context(paths),
            sources: sources.clone(),
            http: self.http_options(),
        }
    }

    /// Where the models.dev registry is read from and whether it may be
    /// fetched. The cache lives in the cache dir.
    pub fn models_source(&self, paths: &Paths) -> rb_providers::models::ModelsSource {
        rb_providers::models::ModelsSource {
            cache_dir: paths.cache_dir.clone(),
            path_override: self.models_path_override.clone(),
            url: self.models_url.clone(),
            fetch_enabled: self.models_fetch_enabled,
        }
    }
}

/// Env var: read the registry from an explicit local file (skips the network).
pub const ENV_MODELS_PATH: &str = "RUSTBUCKET_MODELS_PATH";
/// Env var: override the registry URL.
pub const ENV_MODELS_URL: &str = "RUSTBUCKET_MODELS_URL";
/// Env var: never fetch; use cache or the bundled snapshot only.
pub const ENV_DISABLE_FETCH: &str = "RUSTBUCKET_DISABLE_MODELS_FETCH";

/// Settings for context compaction: the host's defaults, which
/// `rb.opt.compaction` patches per session.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionConfig {
    /// Compact on its own: before a request once the context passes
    /// `threshold`, and when the provider rejects a request as too long.
    /// `/compact` works either way.
    pub enabled: bool,
    /// Share of the usable window (the context window minus the reserved
    /// output) at which a request is preceded by a compaction. Written as a
    /// fraction (`0.85`) or a percentage (`85`).
    pub threshold: f32,
    /// Estimated tokens of the most recent messages kept verbatim.
    pub keep_recent_tokens: u32,
    /// Model that writes the summary, on the session's provider. `None` uses
    /// the session's own model. A cheaper model saves cost and time.
    pub model: Option<String>,
    /// The tuning knobs of `rb.opt.compaction`: what the summarizer reads,
    /// the summary's budget and the clear stage. Set only by `rb.opt`.
    pub limits: rb_agent::context::compact::CompactionLimits,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold: 0.85,
            keep_recent_tokens: 20_000,
            model: None,
            limits: Default::default(),
        }
    }
}

impl CompactionConfig {
    /// Settings for a session, before the engine fills in the model facts.
    pub fn settings(&self) -> CompactionSettings {
        CompactionSettings {
            auto: self.enabled,
            threshold: self.threshold,
            keep_recent_tokens: self.keep_recent_tokens,
            summary_model: self.model.clone(),
            limits: self.limits,
            ..CompactionSettings::default()
        }
    }
}

/// MCP settings: the defaults, which `rb.opt.mcp` patches. The servers are
/// declared in `rb.opt.mcp.servers` and in the `mcp.json` files:
/// `<config>/mcp.json` for the user, and `.mcp.json` and `.rustbucket/mcp.json` at
/// the project root.
#[derive(Clone, Debug, PartialEq)]
pub struct McpConfig {
    /// How long a server may take to start, through its first tool list.
    pub startup_timeout_ms: u64,
    /// How long a tool call may go without an answer or progress.
    pub call_idle_timeout_ms: u64,
    /// How long a turn waits for servers still starting before it goes on
    /// without their tools.
    pub connect_wait_ms: u64,
    /// The longest tool name the model sees.
    pub name_cap: usize,
    /// The tools `rustbucket mcp serve` offers an MCP client, by name. `None` offers
    /// every tool of the session except the ones that need the turn loop.
    pub serve_tools: Option<Vec<String>>,
}

impl Default for McpConfig {
    fn default() -> Self {
        let defaults = rb_lua::config_mcp::defaults();
        Self {
            startup_timeout_ms: defaults.startup_timeout_ms,
            call_idle_timeout_ms: defaults.call_idle_timeout_ms,
            connect_wait_ms: defaults.connect_wait_ms,
            name_cap: defaults.name_cap,
            serve_tools: defaults.serve.tools,
        }
    }
}

/// The daemon's environment, which `${VAR}` in server files reads and
/// stdio servers inherit.
pub fn process_env() -> std::collections::BTreeMap<String, String> {
    env::vars().collect()
}

/// Default for [`Settings::stream_idle_timeout_secs`]: ten minutes, the
/// read timeout the Anthropic SDKs use. A stalled connection still ends on
/// its own, and the wait is long enough for a model that reasons silently
/// or a provider that sends a large tool call in one piece once it is done.
pub const DEFAULT_STREAM_IDLE_TIMEOUT_SECS: u64 = 600;

impl AppConfig {
    pub fn load() -> Result<Self> {
        let paths = resolve_paths(|key| env::var_os(key))?;
        let socket_path = paths.data_dir.join("rustbucket.sock");
        let pid_path = paths.data_dir.join("rustbucket.pid");

        let number = |var: &str| env::var(var).ok().and_then(|v| v.parse::<u64>().ok());
        let defaults = Settings::default();

        let provider = env::var("RUSTBUCKET_PROVIDER")
            .ok()
            .unwrap_or_else(|| defaults.provider.to_string());

        let model = env::var("RUSTBUCKET_MODEL")
            .ok()
            .unwrap_or_else(|| default_model_for_provider(&provider));

        let transport = rb_providers::TransportLimits::from_env();
        let max_retries = transport.max_retries.unwrap_or(defaults.max_retries);

        let stream_idle_timeout_secs = transport
            .stream_idle_timeout_secs
            .unwrap_or(defaults.stream_idle_timeout_secs);

        // Zero is not a usable limit. Treat it as "not set".
        let max_output_tokens = number("RUSTBUCKET_MAX_OUTPUT_TOKENS")
            .and_then(|v| u32::try_from(v).ok())
            .filter(|limit| *limit > 0);

        let reasoning_effort =
            resolve_reasoning_effort(env::var("RUSTBUCKET_REASONING_EFFORT").ok().as_deref());

        let max_spawn_depth = number("RUSTBUCKET_MAX_SPAWN_DEPTH")
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(defaults.max_spawn_depth);

        let max_tool_result_chars = number("RUSTBUCKET_MAX_TOOL_RESULT_CHARS")
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(defaults.max_tool_result_chars);

        let models_path_override = env::var(ENV_MODELS_PATH)
            .ok()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let models_url = env::var(ENV_MODELS_URL).ok().filter(|u| !u.is_empty());
        let models_fetch_enabled = !env::var(ENV_DISABLE_FETCH)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        Ok(Self {
            paths,
            settings: Settings {
                provider: ProviderId::from_name(&provider),
                model,
                max_retries,
                max_retry_delay_secs: transport.max_retry_delay_secs,
                stream_idle_timeout_secs,
                max_output_tokens,
                reasoning_effort,
                max_spawn_depth,
                max_tool_result_chars,
                compaction: defaults.compaction,
                snapshots: defaults.snapshots,
                add_dirs: defaults.add_dirs,
                models_path_override,
                models_url,
                models_fetch_enabled,
            },
            socket_path,
            pid_path,
        })
    }
}

/// The reasoning effort from `RUSTBUCKET_REASONING_EFFORT` (`env`), else the
/// default. A value that names no level is logged and skipped.
fn resolve_reasoning_effort(env: Option<&str>) -> ReasoningEffort {
    env.and_then(|value| {
        let level = ReasoningEffort::parse(value);
        if level.is_none() {
            tracing::warn!(
                value,
                "RUSTBUCKET_REASONING_EFFORT: unknown reasoning effort; expected off, low, \
                 medium, high, xhigh or max"
            );
        }
        level
    })
    .unwrap_or_default()
}

/// Resolve once for every daemon and client. Rustbucket variables name
/// final directories. XDG variables name absolute roots shared with other
/// applications. Exports are durable user data, historically next to state.
fn resolve_paths(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Result<Paths> {
    let dir = |key: &str| get(key).filter(|v| !v.is_empty()).map(PathBuf::from);
    let xdg = |key: &str| {
        dir(key)
            .filter(|p| p.is_absolute())
            .map(|p| p.join("rustbucket"))
    };
    let home = dir("HOME");
    let data = dir("RUSTBUCKET_DATA_DIR");
    let state = data
        .clone()
        .or_else(|| xdg("XDG_STATE_HOME"))
        .or_else(|| home.as_ref().map(|h| h.join(".local/state/rustbucket")))
        .ok_or_else(|| anyhow::anyhow!("set HOME, XDG_STATE_HOME or RUSTBUCKET_DATA_DIR"))?;
    let home = home.unwrap_or_default();
    let config = dir("RUSTBUCKET_CONFIG_DIR")
        .or_else(|| xdg("XDG_CONFIG_HOME"))
        .unwrap_or_else(|| home.join(".config/rustbucket"));
    let mut paths = Paths::new(state, config);
    paths.cache_dir = dir("RUSTBUCKET_CACHE_DIR")
        .or_else(|| xdg("XDG_CACHE_HOME"))
        .unwrap_or_else(|| home.join(".cache/rustbucket"));
    paths.sessions_dir = resolve_sessions_dir(get("RUSTBUCKET_SESSIONS_DIR"), &paths.data_dir);
    if let Some(shared) = data.or_else(|| xdg("XDG_DATA_HOME")) {
        paths.exports_dir = shared.join("exports");
    }
    Ok(paths)
}

/// The sessions directory: `RUSTBUCKET_SESSIONS_DIR`, else `sessions` under
/// the data dir. An empty variable counts as unset. Everything else the
/// daemon writes stays under the data dir, so a sandbox can keep its runtime
/// files private while the sessions persist on a host directory.
pub fn resolve_sessions_dir(
    override_dir: Option<std::ffi::OsString>,
    data_dir: &std::path::Path,
) -> PathBuf {
    override_dir
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| data_dir.join("sessions"), PathBuf::from)
}

/// The nearest `.rustbucket/init.lua` along the walk of [`project_config_dirs`],
/// or `None` when there is none.
pub fn discover_project_init_lua(start_dir: &std::path::Path) -> Option<PathBuf> {
    project_config_dirs(start_dir)
        .map(|dir| dir.join("init.lua"))
        .find(|candidate| candidate.exists())
}

pub fn default_model_for_provider(provider: &str) -> String {
    // Uses the built-in catalog only — this runs on every CLI invocation
    // (during AppConfig::load), before any user Lua is evaluated.
    let registry = providers::builtin_catalog();
    if let Some(cfg) = registry.iter().find(|p| p.name == provider) {
        return cfg.default_model.clone();
    }
    "gpt-6-astra".to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_sessions_dir_follows_the_override_else_the_data_dir() {
        let os = |v: &str| Some(std::ffi::OsString::from(v));
        assert_eq!(
            resolve_sessions_dir(os("/host/sessions"), std::path::Path::new("/t/data")),
            PathBuf::from("/host/sessions")
        );
        assert_eq!(
            resolve_sessions_dir(None, std::path::Path::new("/t/data")),
            PathBuf::from("/t/data/sessions")
        );
        // An empty variable counts as unset.
        assert_eq!(
            resolve_sessions_dir(os(""), std::path::Path::new("/t/data")),
            PathBuf::from("/t/data/sessions")
        );
    }

    #[test]
    fn directory_precedence_and_legacy_layout() {
        let resolve = |overrides: &[(&str, &str)]| {
            resolve_paths(|key| {
                overrides
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| (*v).into())
            })
            .unwrap()
        };
        let roots = [
            ("HOME", "/home/u"),
            ("XDG_CACHE_HOME", "/cache"),
            ("XDG_CONFIG_HOME", "/config"),
            ("XDG_STATE_HOME", "/state"),
            ("XDG_DATA_HOME", "/share"),
        ];
        let legacy = resolve(&roots[..1]);
        assert_eq!(
            legacy.data_dir,
            PathBuf::from("/home/u/.local/state/rustbucket")
        );
        assert_eq!(legacy.exports_dir, legacy.data_dir.join("exports"));
        assert_eq!(
            legacy.config_dir,
            PathBuf::from("/home/u/.config/rustbucket")
        );
        assert_eq!(legacy.cache_dir, PathBuf::from("/home/u/.cache/rustbucket"));
        let relocated = resolve(&roots);
        assert_eq!(relocated.config_dir, PathBuf::from("/config/rustbucket"));
        assert_eq!(relocated.cache_dir, PathBuf::from("/cache/rustbucket"));
        assert_eq!(
            relocated.sessions_dir,
            PathBuf::from("/state/rustbucket/sessions")
        );
        assert_eq!(relocated.logs_dir, PathBuf::from("/state/rustbucket/logs"));
        assert_eq!(
            relocated.exports_dir,
            PathBuf::from("/share/rustbucket/exports")
        );
        let mut all = roots.to_vec();
        all.extend([
            ("RUSTBUCKET_DATA_DIR", "/rb"),
            ("RUSTBUCKET_SESSIONS_DIR", "/sessions"),
            ("RUSTBUCKET_CONFIG_DIR", "/conf"),
            ("RUSTBUCKET_CACHE_DIR", "/cached"),
        ]);
        let explicit = resolve(&all);
        assert_eq!(explicit.config_dir, PathBuf::from("/conf"));
        assert_eq!(explicit.cache_dir, PathBuf::from("/cached"));
        assert_eq!(explicit.sessions_dir, PathBuf::from("/sessions"));
        assert_eq!(explicit.logs_dir, PathBuf::from("/rb/logs"));
        assert_eq!(explicit.exports_dir, PathBuf::from("/rb/exports"));
        for invalid in ["", "relative"] {
            for (k, v) in &mut all[1..] {
                *v = if k.starts_with("XDG_") { invalid } else { "" };
            }
            let ignored = resolve(&all);
            assert_eq!(ignored.config_dir, legacy.config_dir);
            assert_eq!(ignored.cache_dir, legacy.cache_dir);
            assert_eq!(ignored.sessions_dir, legacy.sessions_dir);
            assert_eq!(ignored.exports_dir, legacy.exports_dir);
        }
    }

    use super::*;
    use std::fs;

    #[test]
    fn discover_project_init_lua_finds_file_from_the_root_and_from_below() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Set up: root/.git/ + root/.rustbucket/init.lua + root/src/foo/bar/
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".rustbucket")).unwrap();
        fs::create_dir_all(root.join("src/foo/bar")).unwrap();
        fs::write(root.join(".rustbucket/init.lua"), "").unwrap();

        for start in ["", "src", "src/foo/bar"] {
            let found = discover_project_init_lua(&root.join(start));
            assert_eq!(found, Some(root.join(".rustbucket/init.lua")), "{start}");
        }
    }

    #[test]
    fn discover_project_init_lua_stops_at_git_root() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path();

        // outer/.rustbucket/init.lua exists but outer has no .git
        // outer/project/.git/ exists but no .rustbucket inside project
        fs::create_dir_all(outer.join(".rustbucket")).unwrap();
        fs::create_dir_all(outer.join("project/.git")).unwrap();
        fs::create_dir_all(outer.join("project/src")).unwrap();
        fs::write(outer.join(".rustbucket/init.lua"), "").unwrap();

        // Walking from project/src should stop at project/.git and
        // not find outer/.rustbucket/init.lua.
        let found = discover_project_init_lua(&outer.join("project/src"));
        assert_eq!(found, None);
    }

    #[test]
    fn discover_project_init_lua_worktree_git_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Worktree: .git is a file, not a directory.
        fs::write(root.join(".git"), "gitdir: ../.bare").unwrap();
        fs::create_dir_all(root.join(".rustbucket")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".rustbucket/init.lua"), "").unwrap();

        let found = discover_project_init_lua(&root.join("src"));
        assert_eq!(found, Some(root.join(".rustbucket/init.lua")));
    }

    #[test]
    fn discover_project_init_lua_returns_none_when_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();

        let found = discover_project_init_lua(&root.join("src"));
        assert_eq!(found, None);
    }

    #[test]
    fn idle_timeout_comes_from_the_settings_and_zero_disables_it() {
        let mut settings = Settings {
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: 120,
            ..Settings::default()
        };
        assert_eq!(
            settings.stream_options().idle_timeout,
            Some(std::time::Duration::from_secs(120))
        );
        settings.stream_idle_timeout_secs = 0;
        assert_eq!(settings.stream_options().idle_timeout, None);
    }

    #[test]
    fn reasoning_effort_comes_from_the_environment_then_the_default() {
        assert_eq!(resolve_reasoning_effort(Some("OFF")), ReasoningEffort::Off);
        assert_eq!(
            resolve_reasoning_effort(Some("extreme")),
            ReasoningEffort::Medium,
            "an unknown value is skipped, not fatal"
        );
        assert_eq!(resolve_reasoning_effort(None), ReasoningEffort::Medium);
    }
}
