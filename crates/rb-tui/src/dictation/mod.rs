//! Native dictation (speech-to-text) for the rustbucket TUI.
//!
//! A keybinding starts mic recording; tap again stops and transcribes (STT),
//! then inserts at the cursor — unicode-safe, non-blocking, with a
//! recording/transcribing indicator.
//!
//! Cleanup ("refine") is NOT done here. The runtime hands the raw transcript to
//! the daemon (`RefineDictation` IPC), which runs it through the existing
//! provider interface — so there is no client-side LLM call or duplicate HTTP
//! client, and no dictation-specific provider/key env vars.
//!
//! Module layout:
//! - [`config`] — Lua-driven config + prompt resolution (string / function /
//!   file).
//! - [`capture`] — mic → 16 kHz mono WAV via `ffmpeg`.
//! - [`stt`] — STT engine trait + swappable backends.
//! - [`setup`] — whisper.cpp detect / install / doctor.
//! - [`insert`] — native, unicode-safe cursor insertion.
//!
//! [`DictationRegistry`] is the shared state the `rb.dictation.*` Lua API
//! mutates and the TUI runtime reads. The async record→transcribe pipeline runs
//! in a background tokio task and reports progress + the transcript back over a
//! [`DictationEvent`] channel, so the UI never blocks.

pub mod capture;
pub mod config;
pub mod insert;
pub mod setup;
pub mod stt;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use config::{DictationConfig, EffectiveConfig};

// ---------------------------------------------------------------------------
// State machine
// ---------------------------------------------------------------------------

/// The phases the dictation pipeline moves through. `Idle` is the resting
/// state; the rest are surfaced in the statusline as an animated indicator.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum DictationPhase {
    #[default]
    Idle,
    Recording,
    Transcribing,
    Refining,
    /// An error occurred; the message is held in the registry's `last_error`.
    Error,
}

impl DictationPhase {
    pub fn is_active(&self) -> bool {
        !matches!(self, DictationPhase::Idle)
    }

    /// Lowercase token for the statusline indicator.
    pub fn as_str(&self) -> &'static str {
        match self {
            DictationPhase::Idle => "idle",
            DictationPhase::Recording => "recording",
            DictationPhase::Transcribing => "transcribing",
            DictationPhase::Refining => "refining",
            DictationPhase::Error => "error",
        }
    }
}

/// Display snapshot consumed by the statusline segment (serialized into the
/// Lua `state.dictation` table each frame).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationSnapshot {
    pub enabled: bool,
    pub active: bool,
    pub phase: String,
    pub engine: String,
    pub model: Option<String>,
    pub refine_enabled: bool,
    pub error: Option<String>,
    /// Animated indicator frame (a braille spinner glyph) computed by the
    /// runtime from its clock while a pipeline phase is active, so the
    /// statusline segment can show a live "recording"/"transcribing"
    /// animation. `None` when idle.
    pub spinner: Option<String>,
}

/// Messages sent from the background pipeline task to the runtime.
#[derive(Clone, Debug)]
pub enum DictationEvent {
    PhaseChanged(DictationPhase),
    /// Final refined text, ready to insert at the cursor.
    TextReady(String),
    /// The pipeline failed; `msg` is surfaced to the user.
    Error(String),
}

// ---------------------------------------------------------------------------
// Registry: config + runtime/env overrides, shared with the Lua API.
// ---------------------------------------------------------------------------

/// Shared dictation state. Backs `rb.dictation.*`. The TUI runtime reads
/// [`DictationRegistry::effective`] when starting a recording, and mirrors the
/// pipeline phase back here for the statusline via [`DictationRegistry::snapshot`].
#[derive(Clone, Debug, Default)]
pub struct DictationRegistry {
    config: DictationConfig,
    /// `/dictation on|off` override.
    enabled_override: Option<bool>,
    /// `/dictation model <name>` override (whisper.cpp model path/name).
    stt_model_override: Option<String>,
    /// `/dictation refine on|off` override.
    refine_enabled_override: Option<bool>,
    phase: DictationPhase,
    last_error: Option<String>,
    /// An isolated UI (the headless driver) has no microphone and runs no
    /// dictation command.
    isolated: bool,
}

impl DictationRegistry {
    pub fn set_isolated(&mut self, isolated: bool) {
        self.isolated = isolated;
    }

    pub fn is_isolated(&self) -> bool {
        self.isolated
    }

    /// Replace the config (from `rb.dictation.setup`).
    pub fn setup(&mut self, config: DictationConfig) {
        self.config = config;
    }

    pub fn config(&self) -> &DictationConfig {
        &self.config
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled_override.unwrap_or(self.config.enabled)
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled_override = Some(enabled);
    }

    pub fn set_stt_model(&mut self, model: Option<String>) {
        self.stt_model_override = model;
    }

    pub fn set_refine_enabled(&mut self, enabled: bool) {
        self.refine_enabled_override = Some(enabled);
    }

    pub fn phase(&self) -> DictationPhase {
        self.phase.clone()
    }

    pub fn set_phase(&mut self, phase: DictationPhase) {
        if phase == DictationPhase::Error {
            // Error detail is carried separately; only mark the phase.
        }
        if phase == DictationPhase::Idle || phase == DictationPhase::Recording {
            self.last_error = None;
        }
        self.phase = phase;
    }

    pub fn set_error(&mut self, msg: String) {
        self.last_error = Some(msg);
        self.phase = DictationPhase::Error;
    }

    pub fn clear_error(&mut self) {
        self.last_error = None;
        if self.phase == DictationPhase::Error {
            self.phase = DictationPhase::Idle;
        }
    }

    /// The effective STT model path, applying the `/dictation model` override
    /// then the `RUSTBUCKET_DICTATION_MODEL` env var.
    pub fn effective_model(&self) -> Option<PathBuf> {
        if let Some(m) = &self.stt_model_override {
            return Some(PathBuf::from(m));
        }
        if let Some(m) = config::env_str("RUSTBUCKET_DICTATION_MODEL") {
            return Some(PathBuf::from(m));
        }
        self.config.stt.whisper_cpp.model.clone()
    }

    /// Resolve config + runtime + env overrides into an [`EffectiveConfig`]
    /// that the engine builders consume.
    pub fn effective(&self) -> EffectiveConfig {
        let mut stt = self.config.stt.clone();
        if let Some(m) = &self.stt_model_override {
            stt.whisper_cpp.model = Some(PathBuf::from(m));
        } else if let Some(m) = config::env_str("RUSTBUCKET_DICTATION_MODEL") {
            stt.whisper_cpp.model = Some(PathBuf::from(m));
        }

        let mut refine = self.config.refine.clone();
        // Refine routing (provider + model) comes solely from config — the
        // daemon runs cleanup through the registry provider, so there are no
        // dictation-specific provider/model/key env vars. Only the on/off
        // toggle is overridable (slash command or env).
        let refine_enabled = self
            .refine_enabled_override
            .or_else(|| config::env_bool("RUSTBUCKET_DICTATION_REFINE"))
            .unwrap_or(refine.enabled);
        refine.enabled = refine_enabled;

        let enabled = self
            .enabled_override
            .or_else(|| config::env_bool("RUSTBUCKET_DICTATION_ENABLED"))
            .unwrap_or(self.config.enabled);

        EffectiveConfig {
            enabled,
            stt,
            capture: self.config.capture.clone(),
            refine,
        }
    }

    /// Snapshot for the statusline.
    pub fn snapshot(&self) -> DictationSnapshot {
        let eff = self.effective();
        DictationSnapshot {
            enabled: self.is_enabled(),
            active: self.phase.is_active(),
            phase: self.phase.as_str().to_string(),
            engine: eff.stt.engine.clone(),
            model: eff
                .stt
                .whisper_cpp
                .model
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .or_else(|| eff.stt.api.as_ref().and_then(|a| a.model.clone())),
            refine_enabled: eff.refine.enabled,
            error: self.last_error.clone(),
            spinner: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Engine construction
// ---------------------------------------------------------------------------

/// Build the configured STT backend from an [`EffectiveConfig`].
pub fn build_stt_engine(eff: &EffectiveConfig) -> Result<Box<dyn stt::SttEngine>> {
    match eff.stt.engine.as_str() {
        "whisper-cpp" => {
            let (binary, model) = setup::require_whisper_cpp(Some(&eff.stt.whisper_cpp))?;
            Ok(Box::new(stt::WhisperCppEngine::new(
                binary,
                model,
                eff.stt.whisper_cpp.language.clone(),
            )))
        }
        "openai-whisper" => {
            let model = eff
                .stt
                .whisper_cpp
                .model
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "turbo".to_string());
            Ok(Box::new(stt::OpenAIWhisperEngine::new(model)))
        }
        "command" => {
            let argv = eff
                .stt
                .command
                .clone()
                .ok_or_else(|| anyhow!("stt engine `command` requires stt.command argv"))?;
            Ok(Box::new(stt::CommandEngine { argv }))
        }
        "openai-api" | "zai-api" => {
            let api = eff
                .stt
                .api
                .clone()
                .or_else(|| default_api_for(&eff.stt.engine))
                .ok_or_else(|| {
                    anyhow!("stt engine `{}` requires stt.api config", eff.stt.engine)
                })?;
            let base_url = api
                .base_url
                .clone()
                .or_else(|| default_base_url_for(&eff.stt.engine))
                .ok_or_else(|| anyhow!("stt.api.base_url not set"))?;
            let api_key = stt::resolve_api_key(&api)?;
            let model = api
                .model
                .clone()
                .or_else(|| default_stt_api_model(&eff.stt.engine))
                .ok_or_else(|| anyhow!("stt.api.model not set"))?;
            Ok(Box::new(stt::ApiEngine {
                base_url,
                api_key,
                model,
            }))
        }
        other => Err(anyhow!("unknown stt engine {other:?}")),
    }
}

fn default_api_for(engine: &str) -> Option<config::ApiSttConfig> {
    match engine {
        "zai-api" => Some(config::ApiSttConfig {
            base_url: Some("https://api.z.ai/api/paas/v4".to_string()),
            api_key_env: Some("ZAI_API_KEY".to_string()),
            model: Some("glm-4.5-flash".to_string()),
        }),
        "openai-api" => Some(config::ApiSttConfig {
            base_url: Some("https://api.openai.com/v1".to_string()),
            api_key_env: Some("OPENAI_API_KEY".to_string()),
            model: Some("whisper-1".to_string()),
        }),
        _ => None,
    }
}

fn default_base_url_for(engine: &str) -> Option<String> {
    default_api_for(engine).and_then(|a| a.base_url)
}

fn default_stt_api_model(engine: &str) -> Option<String> {
    default_api_for(engine).and_then(|a| a.model)
}

// ---------------------------------------------------------------------------
// Temp-file cleanup
// ---------------------------------------------------------------------------

/// Filename prefix shared by every dictation temp WAV. A recording path is
/// `<temp_dir>/rustbucket-dictation-<pid>-<seq>.wav` (see
/// `TuiRuntime::dictation_wav_path`).
const DICTATION_WAV_PREFIX: &str = "rustbucket-dictation-";

/// Remove a dictation temp file (recording WAV or STT sidecar), fail-soft.
///
/// A missing file is silent; any other removal error is logged at debug level
/// and swallowed. Cleanup must never surface as a user-facing error or abort a
/// caller's happy path.
pub(crate) fn cleanup_temp_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => tracing::debug!(?path, "removed dictation temp file"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::debug!(?path, error = %e, "could not remove dictation temp file"),
    }
}

/// RAII guard that deletes a recording WAV when it drops.
///
/// Owning the path in a `Drop` type means every exit from the transcribe
/// pipeline — success, STT error, early return, or panic — removes the WAV
/// without a manual `remove_file` at each site. Deletion is fail-soft (see
/// [`cleanup_temp_file`]).
pub(crate) struct WavCleanup {
    path: PathBuf,
}

impl WavCleanup {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// The guarded WAV path, to hand to the STT engine while the guard lives.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for WavCleanup {
    fn drop(&mut self) {
        cleanup_temp_file(&self.path);
    }
}

/// Parse the pid out of a dictation WAV filename, or `None` when `name` is not
/// an exact `rustbucket-dictation-<pid>-<seq>.wav` match. Both `<pid>` and
/// `<seq>` must be non-empty digit runs so the sweep can never match an
/// unrelated file.
fn parse_dictation_wav_pid(name: &str) -> Option<u32> {
    let rest = name
        .strip_prefix(DICTATION_WAV_PREFIX)?
        .strip_suffix(".wav")?;
    let (pid, seq) = rest.split_once('-')?;
    if seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    pid.parse::<u32>().ok()
}

/// True while `/proc/<pid>` exists. Linux-only, which is all rustbucket targets;
/// used solely to decide whether an orphaned WAV's owning process is still
/// alive before removing the file.
#[cfg(target_os = "linux")]
fn pid_is_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(not(target_os = "linux"))]
fn pid_is_alive(_pid: u32) -> bool {
    // Non-Linux: assume alive so the sweep never deletes a file it can't
    // reason about.
    true
}

/// Remove orphaned dictation WAVs left in `dir` by processes that have since
/// exited. Only files named exactly `rustbucket-dictation-<pid>-<seq>.wav` are
/// considered, and only when `/proc/<pid>` no longer exists; anything else is
/// left untouched. Returns the number of files removed. Fail-soft throughout.
pub fn sweep_orphan_wavs(dir: &Path) -> usize {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(pid) = parse_dictation_wav_pid(name) else {
            continue;
        };
        if pid_is_alive(pid) {
            continue;
        }
        if std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    tracing::debug!(removed, dir = ?dir, "dictation orphan WAV sweep");
    removed
}

/// Sweep the system temp dir for orphaned dictation WAVs. Call once at TUI
/// startup. A temp dir can hold a hundred thousand entries, so the sweep runs
/// on a thread of its own, off the startup path. Not as a blocking task of
/// the runtime: the runtime waits for those when it shuts down, and a quit
/// right after the start would wait for the sweep.
pub fn sweep_orphan_wavs_in_temp() {
    detach(|| {
        sweep_orphan_wavs(&std::env::temp_dir());
    });
}

/// Run `work` on a thread of its own, which the process does not wait for
/// when it exits.
fn detach(work: impl FnOnce() + Send + 'static) {
    std::thread::spawn(work);
}

// ---------------------------------------------------------------------------
// Async pipeline (runs in a spawned task; never blocks the UI)
// ---------------------------------------------------------------------------

/// Resolved parameters for daemon-side refine, handed from the runtime to the
/// `RefineDictation` IPC once STT produces a transcript. Refine itself runs in
/// the daemon through the existing provider interface — there is no STT-side or
/// client-side LLM call.
#[derive(Clone, Debug)]
pub struct DictationRefineParams {
    pub provider: String,
    pub model: String,
    /// Already-resolved system prompt (empty => daemon default).
    pub prompt: String,
    pub temperature: Option<f32>,
}

/// Transcribe `wav` and report the raw transcript over `tx`. Cleanup (refine)
/// is NOT done here — the runtime routes the transcript to the daemon. This
/// keeps the spawned task free of any LLM/provider code. `stt_prompt` is an
/// already-resolved string (Lua function prompts are resolved on the runtime
/// thread before this is spawned, so no Lua touches happen here).
pub async fn run_pipeline(
    tx: tokio::sync::mpsc::UnboundedSender<DictationEvent>,
    stt: Box<dyn stt::SttEngine>,
    wav: PathBuf,
    stt_prompt: Option<String>,
) {
    let _ = tx.send(DictationEvent::PhaseChanged(DictationPhase::Transcribing));

    // Own the WAV in a scope guard: it's deleted as soon as this function
    // returns — on success, STT error, or empty-transcript — instead of
    // leaking in the (tmpfs-backed) temp dir.
    let wav = WavCleanup::new(wav);

    let transcript = match stt.transcribe(wav.path(), stt_prompt.as_deref()).await {
        Ok(t) => t,
        Err(e) => {
            let _ = tx.send(DictationEvent::Error(format!("transcription failed: {e}")));
            return;
        }
    };

    if transcript.trim().is_empty() {
        let _ = tx.send(DictationEvent::Error(
            "no transcription (empty result)".to_string(),
        ));
        return;
    }

    let _ = tx.send(DictationEvent::TextReady(transcript));
}

/// Helper exposed to the runtime: spawn the STT task detached, returning the
/// JoinHandle so the runtime can abort on cancel.
pub fn spawn_pipeline(
    tx: tokio::sync::mpsc::UnboundedSender<DictationEvent>,
    stt: Box<dyn stt::SttEngine>,
    wav: PathBuf,
    stt_prompt: Option<String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run_pipeline(tx, stt, wav, stt_prompt))
}

// Convenience re-exports for the runtime / Lua binding.
pub use config::DictationCtx;

/// Type alias for the shared registry handle used across the TUI.
pub type SharedDictationRegistry = Arc<Mutex<DictationRegistry>>;

#[cfg(test)]
mod cleanup_tests {
    use super::*;
    use std::path::PathBuf;
    const HANG_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

    /// A WAV path inside `dir` with the real pid-tagged naming scheme.
    fn wav_named(dir: &Path, pid: u32, seq: u32) -> PathBuf {
        dir.join(format!("{DICTATION_WAV_PREFIX}{pid}-{seq}.wav"))
    }

    #[test]
    fn wav_guard_deletes_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let wav = wav_named(dir.path(), std::process::id(), 0);
        std::fs::write(&wav, b"riff").unwrap();
        {
            let _guard = WavCleanup::new(wav.clone());
            assert!(wav.exists(), "file present while guard is alive");
        }
        assert!(!wav.exists(), "guard deletes the WAV when dropped");
    }

    #[test]
    fn cleanup_temp_file_is_fail_soft_on_missing() {
        // Removing a nonexistent file must not panic or error.
        let dir = tempfile::tempdir().unwrap();
        cleanup_temp_file(&dir.path().join("does-not-exist.wav"));
    }

    #[test]
    fn parse_pid_matches_only_exact_pattern() {
        assert_eq!(
            parse_dictation_wav_pid("rustbucket-dictation-1234-7.wav"),
            Some(1234)
        );
        // Wrong prefix / suffix.
        assert_eq!(
            parse_dictation_wav_pid("rustbucket-dictation-1-0.txt"),
            None
        );
        assert_eq!(parse_dictation_wav_pid("other-1-0.wav"), None);
        // Non-numeric pid or seq.
        assert_eq!(
            parse_dictation_wav_pid("rustbucket-dictation-abc-0.wav"),
            None
        );
        assert_eq!(
            parse_dictation_wav_pid("rustbucket-dictation-1-x.wav"),
            None
        );
        // Missing seq segment.
        assert_eq!(parse_dictation_wav_pid("rustbucket-dictation-1.wav"), None);
        assert_eq!(parse_dictation_wav_pid("rustbucket-dictation--0.wav"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sweep_removes_dead_pid_keeps_live_and_nonmatching() {
        let dir = tempfile::tempdir().unwrap();
        // A pid that cannot exist: max pid on Linux is well below u32::MAX, so
        // `/proc/<u32::MAX>` never exists.
        let dead_pid = u32::MAX;
        let live_pid = std::process::id();

        let dead = wav_named(dir.path(), dead_pid, 0);
        let live = wav_named(dir.path(), live_pid, 0);
        let unrelated = dir.path().join("keepme.wav");
        let wrong_ext = dir
            .path()
            .join(format!("{DICTATION_WAV_PREFIX}{dead_pid}-0.txt"));
        for p in [&dead, &live, &unrelated, &wrong_ext] {
            std::fs::write(p, b"x").unwrap();
        }

        let removed = sweep_orphan_wavs(dir.path());

        assert_eq!(removed, 1, "only the dead-pid WAV is swept");
        assert!(!dead.exists(), "dead-pid WAV removed");
        assert!(live.exists(), "live-pid WAV kept");
        assert!(unrelated.exists(), "non-matching file kept");
        assert!(wrong_ext.exists(), "non-.wav file with prefix kept");
    }

    /// Work handed to `detach` does not hold up the shutdown of the runtime
    /// it was started from. As a blocking task of the runtime it did, so a
    /// quit right after the TUI started waited for the temp dir sweep.
    #[test]
    fn detached_work_does_not_hold_up_the_runtime_shutdown() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (outcome, released) = std::sync::mpsc::channel::<bool>();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            detach(move || {
                let got_release = held.recv_timeout(HANG_LIMIT).is_ok();
                let _ = outcome.send(got_release);
            });
        });
        // The detached work waits for this release. If the runtime waited
        // for the work, the drop would only return once the work gave up.
        drop(runtime);
        release.send(()).unwrap();
        assert!(
            released.recv_timeout(HANG_LIMIT).unwrap(),
            "the runtime waited for the detached work"
        );
    }

    #[test]
    fn sweep_missing_dir_is_fail_soft() {
        assert_eq!(
            sweep_orphan_wavs(Path::new("/no/such/dir/rustbucket-xyz")),
            0
        );
    }
}

#[cfg(all(test, unix))]
mod pipeline_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[tokio::test]
    async fn pipeline_deletes_wav_on_success_and_error() {
        struct FixStt;
        #[async_trait::async_trait]
        impl stt::SttEngine for FixStt {
            async fn transcribe(&self, _w: &Path, _p: Option<&str>) -> Result<String> {
                Ok("ok".to_string())
            }
            fn name(&self) -> &str {
                "fix"
            }
        }
        struct ErrStt;
        #[async_trait::async_trait]
        impl stt::SttEngine for ErrStt {
            async fn transcribe(&self, _w: &Path, _p: Option<&str>) -> Result<String> {
                Err(anyhow!("stt exploded"))
            }
            fn name(&self) -> &str {
                "err"
            }
        }

        // Success path: the WAV is gone once the pipeline returns.
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("rustbucket-dictation-1-0.wav");
        std::fs::write(&wav, b"riff").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        run_pipeline(tx, Box::new(FixStt), wav.clone(), None).await;
        assert!(!wav.exists(), "WAV deleted after successful transcription");

        // Error path: still deleted.
        let wav = dir.path().join("rustbucket-dictation-1-1.wav");
        std::fs::write(&wav, b"riff").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        run_pipeline(tx, Box::new(ErrStt), wav.clone(), None).await;
        assert!(!wav.exists(), "WAV deleted after STT error");
    }

    #[tokio::test]
    async fn pipeline_transcribes_and_reports_raw_transcript() {
        // Fixture STT: ignores wav, returns fixed text. Refine is no longer in
        // the pipeline (it runs in the daemon), so the task reports the raw
        // transcript verbatim.
        struct FixStt;
        #[async_trait::async_trait]
        impl stt::SttEngine for FixStt {
            async fn transcribe(&self, _w: &Path, _p: Option<&str>) -> Result<String> {
                Ok("hello world".to_string())
            }
            fn name(&self) -> &str {
                "fix"
            }
        }

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        run_pipeline(
            tx,
            Box::new(FixStt),
            PathBuf::from("/tmp/ignored.wav"),
            None,
        )
        .await;

        let mut phases = Vec::new();
        let mut final_text = None;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                DictationEvent::PhaseChanged(p) => phases.push(p.as_str().to_string()),
                DictationEvent::TextReady(t) => final_text = Some(t),
                DictationEvent::Error(e) => panic!("unexpected error: {e}"),
            }
        }
        assert!(phases.contains(&"transcribing".to_string()));
        assert_eq!(final_text.as_deref(), Some("hello world"));
    }

    #[tokio::test]
    async fn pipeline_reports_error_on_empty_transcript() {
        struct EmptyStt;
        #[async_trait::async_trait]
        impl stt::SttEngine for EmptyStt {
            async fn transcribe(&self, _w: &Path, _p: Option<&str>) -> Result<String> {
                Ok("   ".to_string())
            }
            fn name(&self) -> &str {
                "empty"
            }
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        run_pipeline(tx, Box::new(EmptyStt), PathBuf::from("/x.wav"), None).await;
        let mut err = None;
        while let Ok(ev) = rx.try_recv() {
            if let DictationEvent::Error(e) = ev {
                err = Some(e);
            }
        }
        assert!(err.unwrap().contains("no transcription"));
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;
    use config::{DictationConfig, PromptSpec, RefineConfig};

    #[test]
    fn overrides_take_effect_in_effective_config() {
        let mut reg = DictationRegistry::default();
        reg.setup(DictationConfig::default());
        reg.set_stt_model(Some("/opt/other-model.bin".to_string()));
        reg.set_refine_enabled(false);
        reg.set_enabled(true);

        let eff = reg.effective();
        assert_eq!(
            eff.stt.whisper_cpp.model.as_deref(),
            Some(std::path::Path::new("/opt/other-model.bin"))
        );
        assert!(!eff.refine.enabled);
        assert!(eff.enabled);
    }

    #[test]
    fn snapshot_reflects_phase_and_engine() {
        let mut reg = DictationRegistry::default();
        reg.setup(DictationConfig::default());
        reg.set_phase(DictationPhase::Recording);
        let snap = reg.snapshot();
        assert!(snap.active);
        assert_eq!(snap.phase, "recording");
        assert_eq!(snap.engine, "whisper-cpp");
    }

    #[test]
    fn error_phase_carries_message_and_clears() {
        let mut reg = DictationRegistry::default();
        reg.set_error("boom".to_string());
        assert_eq!(reg.phase(), DictationPhase::Error);
        assert_eq!(reg.snapshot().error.as_deref(), Some("boom"));
        reg.clear_error();
        assert_eq!(reg.phase(), DictationPhase::Idle);
        assert!(reg.snapshot().error.is_none());
    }

    #[test]
    fn refine_disabled_reflected_in_effective_config() {
        // When refine is disabled, the runtime inserts the raw transcript and
        // never fires the daemon refine IPC — verify the effective config says
        // so.
        let cfg = DictationConfig {
            refine: RefineConfig {
                enabled: false,
                engine: "provider".to_string(),
                provider: Some("zai-coding".to_string()),
                model: Some("glm-4.6".to_string()),
                temperature: Some(0.1),
                prompt: PromptSpec::None,
                command: None,
            },
            ..Default::default()
        };
        let mut reg = DictationRegistry::default();
        reg.setup(cfg);
        assert!(!reg.effective().refine.enabled);
    }
}

#[cfg(test)]
mod key_name_tests {
    use super::*;

    // The Z.ai key is `ZAI_API_KEY` everywhere: the provider catalog, the
    // deprecation notice and here.
    #[test]
    fn the_zai_engine_reads_the_key_the_catalog_names() {
        let api = default_api_for("zai-api").expect("a default");
        assert_eq!(api.api_key_env.as_deref(), Some("ZAI_API_KEY"));
    }
}
