//! whisper.cpp bootstrap: detect → offer install → `/dictation doctor`.
//!
//! Detection order: explicit config → PATH → known locations. The doctor
//! reports present/missing + a fix. Install commands are *proposed* (they go
//! through rustbucket's permission/approval flow when the user runs them); this
//! module never silently runs a download or build.

use anyhow::Result;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::config::WhisperCppConfig;

/// The facts about the machine that detection reads: the home directory the
/// known locations hang off, and the `PATH` programs are looked up on. A test
/// names its own, so what is installed here never changes its answer.
#[derive(Clone, Debug, Default)]
pub struct Probe {
    home: Option<PathBuf>,
    path: Option<OsString>,
}

impl Probe {
    /// This machine, as the process sees it.
    pub fn host() -> Self {
        Self {
            home: std::env::var_os("HOME").map(PathBuf::from),
            path: std::env::var_os("PATH"),
        }
    }

    /// Known whisper-cli locations to probe when neither config nor PATH has
    /// it. Includes the user's proven layout under `~/src/whisper.cpp`.
    fn known_binary_locations(&self) -> Vec<PathBuf> {
        let Some(home) = &self.home else {
            return Vec::new();
        };
        vec![
            home.join("src/whisper.cpp/build/bin/whisper-cli"),
            home.join(".local/bin/whisper-cli"),
        ]
    }

    /// Known model locations to probe when no model is configured.
    fn known_model_locations(&self) -> Vec<PathBuf> {
        let Some(home) = &self.home else {
            return Vec::new();
        };
        vec![home.join(".local/share/whisper-models/ggml-large-v3-turbo.bin")]
    }

    /// A program on the probe's `PATH`.
    fn which(&self, program: &str) -> bool {
        let Some(path) = &self.path else {
            return false;
        };
        std::env::split_paths(path).any(|dir| is_executable(&dir.join(program)))
    }
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// What the bootstrap detected for whisper.cpp + ffmpeg.
#[derive(Clone, Debug, Default)]
pub struct Detection {
    pub binary: Option<PathBuf>,
    pub binary_source: String,
    pub model: Option<PathBuf>,
    pub model_source: String,
    pub ffmpeg: bool,
    pub ffmpeg_source: String,
}

impl Detection {
    /// Everything needed for whisper.cpp STT is present.
    pub fn stt_ready(&self) -> bool {
        self.binary.is_some() && self.model.is_some() && self.ffmpeg
    }
}

/// Resolve the effective binary path from explicit config, PATH, or known
/// locations. Returns `(path, source)` where `source` describes where it came
/// from (for the doctor report).
fn resolve_binary(probe: &Probe, configured: Option<&PathBuf>) -> (Option<PathBuf>, String) {
    if let Some(p) = configured
        && p.exists()
    {
        return (Some(p.clone()), "config".to_string());
    }
    if probe.which("whisper-cli") {
        return (Some(PathBuf::from("whisper-cli")), "PATH".to_string());
    }
    for loc in probe.known_binary_locations() {
        if loc.exists() {
            return (Some(loc), "known-location".to_string());
        }
    }
    (None, String::new())
}

/// Resolve the effective model path.
fn resolve_model(probe: &Probe, configured: Option<&PathBuf>) -> (Option<PathBuf>, String) {
    if let Some(p) = configured
        && p.exists()
    {
        return (Some(p.clone()), "config".to_string());
    }
    for loc in probe.known_model_locations() {
        if loc.exists() {
            return (Some(loc), "known-location".to_string());
        }
    }
    (None, String::new())
}

/// Detect whisper.cpp + ffmpeg availability for the given config.
pub fn detect(config: Option<&WhisperCppConfig>) -> Detection {
    detect_with(&Probe::host(), config)
}

/// [`detect`] against the machine `probe` describes.
pub fn detect_with(probe: &Probe, config: Option<&WhisperCppConfig>) -> Detection {
    let (binary, binary_source) = resolve_binary(probe, config.and_then(|c| c.binary.as_ref()));
    let (model, model_source) = resolve_model(probe, config.and_then(|c| c.model.as_ref()));
    let ffmpeg = probe.which("ffmpeg");
    Detection {
        binary,
        binary_source,
        model,
        model_source,
        ffmpeg,
        ffmpeg_source: if ffmpeg {
            "PATH".to_string()
        } else {
            String::new()
        },
    }
}

/// One doctor check.
#[derive(Clone, Debug)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub fix_hint: Option<String>,
}

/// Aggregated doctor report.
#[derive(Clone, Debug, Default)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn all_ok(&self) -> bool {
        !self.checks.is_empty() && self.checks.iter().all(|c| c.ok)
    }

    /// Render a human-readable report (used by `/dictation doctor`).
    pub fn render(&self) -> String {
        let mut out = String::from("dictation doctor:\n");
        for c in &self.checks {
            let mark = if c.ok { "✓" } else { "✗" };
            out.push_str(&format!("  {mark} {}: {}\n", c.name, c.detail));
            if let Some(fix) = &c.fix_hint {
                out.push_str(&format!("      fix: {fix}\n"));
            }
        }
        if self.all_ok() {
            out.push_str("\nall checks passed — dictation is ready.\n");
        } else {
            out.push_str("\nrun `/dictation setup` for install commands.\n");
        }
        out.trim_end().to_string()
    }
}

/// Run the doctor against the given config.
pub fn doctor(config: Option<&WhisperCppConfig>) -> DoctorReport {
    let det = detect(config);
    let mut checks = Vec::new();

    checks.push(DoctorCheck {
        name: "ffmpeg".to_string(),
        ok: det.ffmpeg,
        detail: if det.ffmpeg {
            "found on PATH".to_string()
        } else {
            "not found (needed for mic capture)".to_string()
        },
        fix_hint: if det.ffmpeg {
            None
        } else {
            Some("install ffmpeg (e.g. `sudo apt install ffmpeg`)".to_string())
        },
    });

    let bin_detail = det
        .binary
        .as_ref()
        .map(|_p| format!("found ({})", det.binary_source))
        .unwrap_or_else(|| "not found".to_string());
    checks.push(DoctorCheck {
        name: "whisper-cli".to_string(),
        ok: det.binary.is_some(),
        detail: bin_detail,
        fix_hint: if det.binary.is_some() {
            None
        } else {
            Some("run `/dictation setup` to install whisper.cpp".to_string())
        },
    });

    let model_detail = det
        .model
        .as_ref()
        .map(|p| format!("found: {}", p.display()))
        .unwrap_or_else(|| "not found".to_string());
    checks.push(DoctorCheck {
        name: "whisper model".to_string(),
        ok: det.model.is_some(),
        detail: model_detail,
        fix_hint: if det.model.is_some() {
            None
        } else {
            Some("run `/dictation setup` to download a model".to_string())
        },
    });

    DoctorReport { checks }
}

/// Proposed install commands. The fast path downloads a prebuilt binary +
/// model; the fallback builds from source. The user runs these through
/// rustbucket's permission flow — this only describes them.
pub fn install_proposals() -> Vec<InstallStep> {
    vec![
        InstallStep {
            label: "fast path: prebuilt whisper.cpp + model".to_string(),
            commands: vec![
                "mkdir -p ~/.local/bin ~/.local/share/whisper-models".to_string(),
                "# download the ggml-large-v3-turbo model into ~/.local/share/whisper-models/"
                    .to_string(),
                "# (see https://huggingface.co/ggerganov/whisper.cpp for the exact URL)"
                    .to_string(),
                "# then point rb.dictation.setup at it, or place whisper-cli on $PATH".to_string(),
            ],
        },
        InstallStep {
            label: "fallback: build whisper.cpp from source".to_string(),
            commands: vec![
                "git clone https://github.com/ggerganov/whisper.cpp.git ~/src/whisper.cpp"
                    .to_string(),
                "cd ~/src/whisper.cpp && cmake -B build && cmake --build build --config Release"
                    .to_string(),
                "# binary: ~/src/whisper.cpp/build/bin/whisper-cli (auto-detected)".to_string(),
                "# model: ./models/download-ggml-model.sh large-v3-turbo".to_string(),
            ],
        },
    ]
}

#[derive(Clone, Debug)]
pub struct InstallStep {
    pub label: String,
    pub commands: Vec<String>,
}

/// Render install proposals as text (for `/dictation setup`).
pub fn render_install() -> String {
    let mut out = String::from("dictation setup — install commands:\n");
    for step in install_proposals() {
        out.push_str(&format!("\n# {}\n", step.label));
        for c in &step.commands {
            out.push_str(&format!("  {c}\n"));
        }
    }
    out.push_str(
        "\nThese commands are NOT run automatically — review and run them yourself (or through \
rustbucket's permission flow). Then run `/dictation doctor`.",
    );
    out.trim_end().to_string()
}

/// Convenience: detect and return a ready-to-use binary+model pair, or an
/// error explaining what's missing. Used by the engine builder so a missing
/// whisper.cpp fails loudly with a fix hint rather than a silent no-op.
pub fn require_whisper_cpp(config: Option<&WhisperCppConfig>) -> Result<(PathBuf, PathBuf)> {
    require_whisper_cpp_with(&Probe::host(), config)
}

/// [`require_whisper_cpp`] against the machine `probe` describes.
fn require_whisper_cpp_with(
    probe: &Probe,
    config: Option<&WhisperCppConfig>,
) -> Result<(PathBuf, PathBuf)> {
    let det = detect_with(probe, config);
    match (det.binary, det.model) {
        (Some(b), Some(m)) => Ok((b, m)),
        (None, _) => Err(anyhow::anyhow!(
            "whisper-cli not found. Run `/dictation setup` then `/dictation doctor`."
        )),
        (_, None) => Err(anyhow::anyhow!(
            "whisper model not found. Run `/dictation setup` then `/dictation doctor`."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn detect_finds_configured_binary_and_model_when_present() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let m = tempfile::NamedTempFile::new().unwrap();
        let cfg = WhisperCppConfig {
            binary: Some(f.path().to_path_buf()),
            model: Some(m.path().to_path_buf()),
            language: "auto".to_string(),
            prompt: super::super::config::PromptSpec::None,
        };
        let det = detect(Some(&cfg));
        assert!(det.binary.is_some());
        assert_eq!(det.binary_source, "config");
        assert!(det.model.is_some());
        assert_eq!(det.model_source, "config");
    }

    /// A machine with nothing installed: no home, nothing on PATH.
    fn bare() -> Probe {
        Probe::default()
    }

    fn missing_config() -> WhisperCppConfig {
        WhisperCppConfig {
            binary: Some(PathBuf::from("/nonexistent/whisper-cli-xyz")),
            model: Some(PathBuf::from("/nonexistent/model-xyz.bin")),
            language: "auto".to_string(),
            prompt: super::super::config::PromptSpec::None,
        }
    }

    #[test]
    fn detect_returns_none_without_anything() {
        // A configured path that does not exist falls through to the PATH and
        // known-location probe, which finds nothing on a bare machine.
        let det = detect_with(&bare(), Some(&missing_config()));
        assert!(det.binary.is_none());
        assert!(det.model.is_none());
        assert!(!det.ffmpeg);
    }

    #[test]
    fn detect_finds_what_the_probe_machine_has() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        let models = home.path().join(".local/share/whisper-models");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&models).unwrap();
        std::fs::write(bin.join("whisper-cli"), "").unwrap();
        std::fs::write(models.join("ggml-large-v3-turbo.bin"), "").unwrap();
        let tools = home.path().join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(tools.join("ffmpeg"), "").unwrap();
        std::fs::set_permissions(tools.join("ffmpeg"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let probe = Probe {
            home: Some(home.path().to_path_buf()),
            path: Some(tools.into_os_string()),
        };

        let det = detect_with(&probe, Some(&missing_config()));

        assert_eq!(det.binary_source, "known-location");
        assert_eq!(det.model_source, "known-location");
        assert!(det.ffmpeg, "an executable on PATH is found");
        assert!(require_whisper_cpp_with(&probe, None).is_ok());
    }

    #[test]
    fn a_file_on_path_that_is_not_executable_is_not_a_program() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("whisper-cli"), "").unwrap();
        let probe = Probe {
            home: None,
            path: Some(dir.path().as_os_str().to_owned()),
        };
        assert!(!probe.which("whisper-cli"));
    }

    #[test]
    fn doctor_report_renders_checks() {
        let report = doctor(None);
        let rendered = report.render();
        assert!(rendered.contains("ffmpeg"));
        assert!(rendered.contains("whisper-cli"));
        assert!(rendered.contains("whisper model"));
    }

    #[test]
    fn doctor_all_ok_only_when_everything_present() {
        let r = DoctorReport {
            checks: vec![
                DoctorCheck {
                    name: "a".into(),
                    ok: true,
                    detail: "d".into(),
                    fix_hint: None,
                },
                DoctorCheck {
                    name: "b".into(),
                    ok: false,
                    detail: "d".into(),
                    fix_hint: None,
                },
            ],
        };
        assert!(!r.all_ok());
        let r2 = DoctorReport {
            checks: vec![DoctorCheck {
                name: "a".into(),
                ok: true,
                detail: "d".into(),
                fix_hint: None,
            }],
        };
        assert!(r2.all_ok());
    }

    #[test]
    fn install_proposals_mention_both_paths() {
        let rendered = render_install();
        assert!(rendered.contains("fast path"));
        assert!(rendered.contains("fallback"));
        assert!(rendered.contains("NOT run automatically"));
    }

    #[test]
    fn require_whisper_cpp_errors_when_missing() {
        let err = require_whisper_cpp_with(&bare(), Some(&missing_config())).unwrap_err();
        assert!(err.to_string().contains("whisper-cli not found"), "{err}");
    }
}
