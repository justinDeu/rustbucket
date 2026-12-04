//! Dictation configuration types.
//!
//! All dictation configuration is Lua *code*, driven through
//! `rb.dictation.setup{}` (see `register_rb_dictation_api` in
//! `src/tui/lua.rs`). There is deliberately no TOML — mirroring rustbucket's
//! Neovim-style "config as code" model.
//!
//! This module is pure data + resolution logic (no `mlua` dependency, no
//! network, no mic) so it can be unit-tested in isolation.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A configurable prompt. Every prompt-shaped option in the dictation config
/// (the whisper hint prompt, the refine prompt) accepts, in priority order:
///
/// 1. an inline [`PromptSpec::Inline`] string,
/// 2. a [`PromptSpec::Function`] `(ctx) -> string` (dynamic / programmatic),
/// 3. a [`PromptSpec::File`] path (for users who keep prompts in files, e.g.
///    the user's existing `~/.config/dictate/*.txt`).
///
/// Inline / function win; `File` is the fallback. Users are never forced to
/// write a file.
#[derive(Clone, Debug, Default)]
pub enum PromptSpec {
    /// No prompt configured.
    #[default]
    None,
    /// Inline string — used verbatim.
    Inline(String),
    /// A function prompt. Holds a callback id resolved through the TUI Lua
    /// host at runtime (`(ctx) -> string`). The actual `mlua::RegistryKey`
    /// lives in the UI host's `CallbackTable`; this module stays `mlua`-free.
    Function(String),
    /// A path to a prompt file, read at resolve time. `~` is expanded.
    File(PathBuf),
}

impl PromptSpec {
    /// Resolve the prompt to an optional string.
    ///
    /// `resolve_function` is invoked only for the [`PromptSpec::Function`]
    /// variant, receiving the callback id and returning the function's string
    /// output. Inline and File variants need no Lua, so this method is fully
    /// testable with a stub resolver.
    pub fn resolve(
        &self,
        resolve_function: impl Fn(&str) -> Result<String>,
    ) -> Result<Option<String>> {
        match self {
            PromptSpec::None => Ok(None),
            PromptSpec::Inline(s) => Ok(Some(s.clone())),
            PromptSpec::Function(id) => match resolve_function(id) {
                Ok(text) if !text.trim().is_empty() => Ok(Some(text)),
                Ok(_) => Ok(None),
                Err(e) => Err(e),
            },
            PromptSpec::File(path) => {
                let expanded = expand_tilde(path);
                let contents = std::fs::read_to_string(&expanded)
                    .with_context(|| format!("reading prompt_file {:?}", expanded))?;
                if contents.trim().is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(contents))
                }
            }
        }
    }

    /// True when this spec needs the TUI Lua host to evaluate a function.
    pub fn needs_function(&self) -> bool {
        matches!(self, PromptSpec::Function(_))
    }
}

/// Expand a leading `~` to `$HOME`. Leaves other paths untouched. Returns the
/// original (lossy) string when `HOME` is unset and the path starts with `~`.
pub fn expand_tilde(path: &std::path::Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        return PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "~".to_string()));
    }
    if let Some(rest) = s.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    path.to_path_buf()
}

/// Runtime context handed to function prompts `(ctx) -> string`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DictationCtx {
    pub working_dir: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Configured capture language (e.g. `"auto"`, `"en"`).
    pub language: Option<String>,
    /// A short tail of the recent transcript, for programmatic prompts that
    /// want conversational context. Bounded; never the whole history.
    pub transcript_excerpt: Option<String>,
}

/// Top-level dictation configuration (the shape of `rb.dictation.setup{}`).
#[derive(Clone, Debug)]
pub struct DictationConfig {
    pub enabled: bool,
    /// `"hold"` (push-to-talk: hold the key to record, release to send) or
    /// `"toggle"` (tap the bound key to start, tap again to send). Both are
    /// fully supported. Hold is detected from the terminal's key-repeat stream,
    /// so it works in any terminal/tmux (no kitty key-release events required).
    pub mode: String,
    /// The key held to record in `"hold"` mode, e.g. `"space"`. A quick tap
    /// (single press, no auto-repeat) types the key literally instead of
    /// recording. Ignored in `"toggle"` mode (which uses a `rb.ui.keymap`
    /// binding, default `<C-S-d>`).
    pub hold_key: String,
    /// In `"hold"` mode, the silence gap (ms): once the hold-key auto-repeat
    /// stream stops for this long, the key is treated as released. Must be
    /// larger than the terminal's key-repeat interval (typically 30-60ms) and
    /// is also the latency before a lone tap types the key.
    pub tap_threshold_ms: u64,
    /// In `"hold"` mode, only engage the gesture when the input is empty (so
    /// space still types normally once you have text). Default `true`.
    pub hold_requires_empty_input: bool,
    /// Default hotkey, e.g. `"<C-S-d>"`. Informational only — the actual toggle
    /// binding is registered through `rb.ui.keymap`.
    pub hotkey: Option<String>,
    pub stt: SttConfig,
    pub capture: CaptureConfig,
    pub refine: RefineConfig,
}

impl Default for DictationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: "hold".to_string(),
            hold_key: "space".to_string(),
            tap_threshold_ms: 200,
            hold_requires_empty_input: true,
            hotkey: None,
            stt: SttConfig::default(),
            capture: CaptureConfig::default(),
            refine: RefineConfig::default(),
        }
    }
}

/// Speech-to-text engine configuration.
#[derive(Clone, Debug)]
pub struct SttConfig {
    /// `"whisper-cpp"` (default) | `"openai-whisper"` | `"command"` |
    /// `"openai-api"` | `"zai-api"`.
    pub engine: String,
    pub whisper_cpp: WhisperCppConfig,
    /// argv for the `"command"` engine (`wav` path appended).
    pub command: Option<Vec<String>>,
    /// Cloud transcription API config for `"openai-api"` / `"zai-api"`.
    pub api: Option<ApiSttConfig>,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            engine: "whisper-cpp".to_string(),
            whisper_cpp: WhisperCppConfig::default(),
            command: None,
            api: None,
        }
    }
}

/// whisper.cpp (default STT) configuration.
#[derive(Clone, Debug)]
pub struct WhisperCppConfig {
    /// Explicit binary path. `None` => auto-detect (config → PATH → known
    /// locations) via [`crate::dictation::setup::detect`].
    pub binary: Option<PathBuf>,
    /// Explicit model path. `None` => auto-detect / auto-download.
    pub model: Option<PathBuf>,
    /// `"auto"` (default) lets whisper detect the language.
    pub language: String,
    pub prompt: PromptSpec,
}

impl Default for WhisperCppConfig {
    fn default() -> Self {
        Self {
            binary: None,
            model: None,
            language: "auto".to_string(),
            prompt: PromptSpec::None,
        }
    }
}

/// Cloud transcription API config (OpenAI / ZAI audio endpoint).
#[derive(Clone, Debug, Default)]
pub struct ApiSttConfig {
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub model: Option<String>,
}

/// Audio capture configuration.
#[derive(Clone, Debug)]
pub struct CaptureConfig {
    /// `"ffmpeg"` (default) — shells out to `ffmpeg -f pulse -i <device>`.
    /// `"cpal"` is recognized as an alternative backend (not yet wired).
    pub backend: String,
    /// PulseAudio source name, default `"default"`.
    pub device: String,
    pub sample_rate: u32,
    /// Hard cap on recording length (seconds). Stops automatically if reached.
    pub max_seconds: u64,
    /// RMS level (dBFS) below which the input is treated as muted. `-80` by
    /// default; the pre-record probe warns when below this.
    pub mute_threshold_db: f32,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            backend: "ffmpeg".to_string(),
            device: "default".to_string(),
            sample_rate: 16_000,
            max_seconds: 600,
            mute_threshold_db: -80.0,
        }
    }
}

/// Transcript refinement ("cleanup") configuration.
#[derive(Clone, Debug)]
pub struct RefineConfig {
    pub enabled: bool,
    /// `"provider"` (default — any provider in the registry) | `"command"` |
    /// `"none"` (raw transcript).
    pub engine: String,
    /// Provider name for `engine = "provider"` (e.g. `"zai"`).
    pub provider: Option<String>,
    /// Model for `engine = "provider"` (e.g. `"glm-4.6"`).
    pub model: Option<String>,
    pub temperature: Option<f32>,
    pub prompt: PromptSpec,
    /// argv for `engine = "command"` (transcript piped on stdin).
    pub command: Option<Vec<String>>,
}

impl Default for RefineConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            engine: "provider".to_string(),
            // Cleanup runs in the daemon through the registry provider. The
            // z.ai coding endpoint + glm-4.6 mirrors the proven `dictate`
            // script; override via `rb.dictation.setup{ refine = { ... } }`.
            provider: Some("zai-coding".to_string()),
            model: Some("glm-4.6".to_string()),
            temperature: Some(0.1),
            prompt: PromptSpec::None,
            command: None,
        }
    }
}

/// Dictation config with runtime overrides + env overrides applied.
///
/// Built by [`DictationRegistry::effective`](super::DictationRegistry::effective).
/// Engine backends consume this, never the raw [`DictationConfig`], so that
/// `/dictation model <name>`, `/dictation refine off`, and the
/// `RUSTBUCKET_DICTATION_*` env vars all take effect uniformly.
#[derive(Clone, Debug)]
pub struct EffectiveConfig {
    pub enabled: bool,
    pub stt: SttConfig,
    pub capture: CaptureConfig,
    pub refine: RefineConfig,
}

/// Read a `RUSTBUCKET_DICTATION_*` boolean env override (`on`/`off`/`1`/`0`).
pub fn env_bool(var: &str) -> Option<bool> {
    match std::env::var(var).ok().map(|s| s.to_lowercase()) {
        Some(s) if s == "on" || s == "1" || s == "true" || s == "yes" => Some(true),
        Some(s) if s == "off" || s == "0" || s == "false" || s == "no" => Some(false),
        _ => None,
    }
}

pub fn env_str(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|s| !s.is_empty())
}

/// Validate that an engine name is one of the known kinds. Returns the
/// canonical error message otherwise. Used by the Lua binding so a typo in
/// `rb.dictation.setup` fails loudly rather than silently doing nothing.
pub fn validate_stt_engine(engine: &str) -> Result<()> {
    const KNOWN: &[&str] = &[
        "whisper-cpp",
        "openai-whisper",
        "command",
        "openai-api",
        "zai-api",
    ];
    if KNOWN.contains(&engine) {
        Ok(())
    } else {
        Err(anyhow!(
            "unknown stt engine {:?} (expected one of {:?})",
            engine,
            KNOWN
        ))
    }
}

pub fn validate_refine_engine(engine: &str) -> Result<()> {
    const KNOWN: &[&str] = &["provider", "command", "none"];
    if KNOWN.contains(&engine) {
        Ok(())
    } else {
        Err(anyhow!(
            "unknown refine engine {:?} (expected one of {:?})",
            engine,
            KNOWN
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn prompt_inline_resolves_verbatim() {
        let spec = PromptSpec::Inline("hello world".to_string());
        let got = spec.resolve(|_| unreachable!("no function")).unwrap();
        assert_eq!(got.as_deref(), Some("hello world"));
    }

    #[test]
    fn prompt_function_uses_resolver_and_priority() {
        // Function wins over a fallback file (they cannot both be `prompt`,
        // but resolution must still prefer the function path).
        let spec = PromptSpec::Function("cb-1".to_string());
        let got = spec
            .resolve(|id| {
                assert_eq!(id, "cb-1");
                Ok("from-function".to_string())
            })
            .unwrap();
        assert_eq!(got.as_deref(), Some("from-function"));
    }

    #[test]
    fn prompt_function_empty_returns_none() {
        let spec = PromptSpec::Function("cb".to_string());
        let got = spec.resolve(|_| Ok("   \n".to_string())).unwrap();
        assert!(got.is_none());
    }

    #[test]
    fn prompt_file_reads_contents() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, "You clean up transcribed speech.").unwrap();
        let spec = PromptSpec::File(f.path().to_path_buf());
        let got = spec.resolve(|_| unreachable!()).unwrap();
        assert!(got.unwrap().contains("clean up transcribed"));
    }

    #[test]
    fn prompt_file_missing_is_error_not_silent_none() {
        let spec = PromptSpec::File(PathBuf::from("/nonexistent/zzz-prompt-999.txt"));
        assert!(spec.resolve(|_| unreachable!()).is_err());
    }

    #[test]
    fn prompt_none_resolves_to_none() {
        assert!(
            PromptSpec::None
                .resolve(|_| unreachable!())
                .unwrap()
                .is_none()
        );
        assert!(!PromptSpec::None.needs_function());
        assert!(PromptSpec::Function("x".into()).needs_function());
    }

    #[test]
    fn expand_tilde_with_home() {
        // SAFETY: single-threaded unit test; set_var is unsafe only in
        // edition 2024 because of potential data races, which don't apply here.
        unsafe {
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test changes the process environment"
            )]
            std::env::set_var("HOME", "/home/test");
        }
        assert_eq!(
            expand_tilde(&PathBuf::from("~")),
            PathBuf::from("/home/test")
        );
        assert_eq!(
            expand_tilde(&PathBuf::from("~/dir/file.txt")),
            PathBuf::from("/home/test/dir/file.txt")
        );
        // Non-tilde paths untouched.
        assert_eq!(
            expand_tilde(&PathBuf::from("/abs/path")),
            PathBuf::from("/abs/path")
        );
    }

    #[test]
    fn defaults_match_ticket_shape() {
        let cfg = DictationConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.mode, "hold");
        assert_eq!(cfg.hold_key, "space");
        assert_eq!(cfg.tap_threshold_ms, 200);
        assert_eq!(cfg.stt.engine, "whisper-cpp");
        assert_eq!(cfg.stt.whisper_cpp.language, "auto");
        assert_eq!(cfg.capture.backend, "ffmpeg");
        assert_eq!(cfg.capture.device, "default");
        assert_eq!(cfg.capture.sample_rate, 16_000);
        assert_eq!(cfg.capture.max_seconds, 600);
        assert!((cfg.capture.mute_threshold_db - -80.0).abs() < f32::EPSILON);
        assert!(cfg.refine.enabled);
        assert_eq!(cfg.refine.engine, "provider");
        assert_eq!(cfg.refine.provider.as_deref(), Some("zai-coding"));
        assert_eq!(cfg.refine.model.as_deref(), Some("glm-4.6"));
    }

    #[test]
    fn engine_validation_rejects_unknown() {
        assert!(validate_stt_engine("whisper-cpp").is_ok());
        assert!(validate_stt_engine("bogus").is_err());
        assert!(validate_refine_engine("provider").is_ok());
        assert!(validate_refine_engine("none").is_ok());
        assert!(validate_refine_engine("bogus").is_err());
    }

    #[test]
    fn env_bool_parses_common_forms() {
        assert_eq!(env_bool("ZZ_NOPE"), None);
        // SAFETY: single-threaded unit test.
        unsafe {
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test changes the process environment"
            )]
            std::env::set_var("RB_TEST_ON", "on");
        }
        assert_eq!(env_bool("RB_TEST_ON"), Some(true));
        unsafe {
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test changes the process environment"
            )]
            std::env::set_var("RB_TEST_OFF", "0");
        }
        assert_eq!(env_bool("RB_TEST_OFF"), Some(false));
        unsafe {
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test changes the process environment"
            )]
            std::env::set_var("RB_TEST_YES", "yes");
        }
        assert_eq!(env_bool("RB_TEST_YES"), Some(true));
    }
}
