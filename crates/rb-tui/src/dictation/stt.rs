//! Speech-to-text engine trait + swappable backends.
//!
//! Nothing here is pinned to whisper.cpp: the [`SttEngine`] trait has
//! `whisper-cpp` (default), `openai-whisper`, `command`, and cloud API
//! (`openai-api` / `zai-api`) implementations. The transcript-parsing and
//! command-construction logic is pure and unit-tested; the live subprocess /
//! network calls are the only non-tested boundary.

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use std::path::{Path, PathBuf};

use super::config::ApiSttConfig;

/// A speech-to-text backend. Transcribes a 16 kHz mono WAV into text.
#[async_trait]
pub trait SttEngine: Send + Sync {
    async fn transcribe(&self, wav_path: &Path, prompt: Option<&str>) -> Result<String>;
    fn name(&self) -> &str;
}

// ---------------------------------------------------------------------------
// whisper.cpp backend (default)
// ---------------------------------------------------------------------------

/// Shells out to `whisper-cli` (whisper.cpp). Mirrors the user's proven
/// pipeline: `whisper-cli -m <model> -l <language> -f <wav> [--prompt <p>]`,
/// capturing stdout and parsing the segment transcript out of it.
pub struct WhisperCppEngine {
    pub binary: PathBuf,
    pub model: PathBuf,
    pub language: String,
}

impl WhisperCppEngine {
    pub fn new(binary: PathBuf, model: PathBuf, language: String) -> Self {
        Self {
            binary,
            model,
            language,
        }
    }
}

#[async_trait]
impl SttEngine for WhisperCppEngine {
    async fn transcribe(&self, wav_path: &Path, prompt: Option<&str>) -> Result<String> {
        let args = whisper_cpp_args(&self.binary, &self.model, wav_path, &self.language, prompt);
        let (program, rest) = args
            .split_first()
            .ok_or_else(|| anyhow!("empty whisper command"))?;
        let output = tokio::process::Command::new(program)
            .args(rest)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .with_context(|| format!("spawning whisper binary {:?}", self.binary))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // whisper-cli prints an error line then its full --help; surface
            // only the first meaningful line, not the usage dump.
            let first = stderr
                .lines()
                .find(|l| {
                    let t = l.trim();
                    !t.is_empty() && !t.starts_with("usage:")
                })
                .unwrap_or("see rustbucket log");
            return Err(anyhow!(
                "whisper-cli failed (status {}): {}",
                output.status,
                first
            ));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let parsed = parse_whisper_output(&stdout);
        if parsed.trim().is_empty() {
            // Fall back to the raw stdout in case a future build drops the
            // timestamp format and prints plain text without `-->` markers.
            return Ok(stdout.trim().to_string());
        }
        Ok(parsed)
    }

    fn name(&self) -> &str {
        "whisper-cpp"
    }
}

/// Build the `whisper-cli` argv. Pure so it can be unit-tested.
pub fn whisper_cpp_args(
    binary: &Path,
    model: &Path,
    wav: &Path,
    language: &str,
    prompt: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        binary.to_string_lossy().into_owned(),
        "-m".to_string(),
        model.to_string_lossy().into_owned(),
        "-l".to_string(),
        language.to_string(),
        // `-nt`: no timestamps — emit plain transcript text. Without this,
        // whisper-cli prints `[00:00:00.000 --> ...]   text`, and the timestamp
        // leaks into the refine input (and sometimes into the inserted result).
        // `-np`: no progress prints. Mirrors the proven `dictate` script.
        "-nt".to_string(),
        "-np".to_string(),
        "-f".to_string(),
        wav.to_string_lossy().into_owned(),
    ];
    if let Some(p) = prompt
        && !p.is_empty()
    {
        args.push("--prompt".to_string());
        args.push(p.to_string());
    }
    args
}

/// Parse whisper.cpp stdout into the bare transcript text.
///
/// whisper-cli prints, per segment, a timestamp line
/// `HH:MM:SS.mmm --> HH:MM:SS.mmm` followed by one or more indented text
/// lines. This extracts the text lines (in order), joins them with spaces, and
/// ignores model-load / timing / progress log lines. If no `-->` markers are
/// present (e.g. `-nt` no-timestamp mode), the whole stdout is returned after
/// stripping obvious log lines.
pub fn parse_whisper_output(stdout: &str) -> String {
    let mut segments: Vec<String> = Vec::new();
    let mut in_segment = false;
    let mut saw_marker = false;

    for raw in stdout.lines() {
        let line = raw.trim_end();
        if let Some(arrow) = line.find("-->") {
            in_segment = true;
            saw_marker = true;
            // whisper-cli prints the timestamp and text on the SAME line:
            // `[00:00:00.000 --> 00:00:07.000]   the text`. Keep the text after
            // the closing `]` so it isn't dropped (the older code skipped the
            // whole line, losing the transcript).
            if let Some(close_rel) = line[arrow..].find(']') {
                let text = line[arrow + close_rel + 1..].trim();
                if !text.is_empty() && !is_whisper_log_line(text) {
                    segments.push(text.to_string());
                }
            }
            continue;
        }
        if in_segment {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                in_segment = false;
                continue;
            }
            // Stop a segment if we hit a log line.
            if is_whisper_log_line(trimmed) {
                in_segment = false;
                continue;
            }
            segments.push(trimmed.to_string());
        }
    }

    if saw_marker {
        return segments.join(" ").trim().to_string();
    }

    // No timestamp markers: assume plain-text transcript with interspersed
    // log lines. Keep everything that doesn't look like a log line.
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_whisper_log_line(l))
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// Heuristic for whisper.cpp / ffmpeg log lines that must never be treated as
/// transcript text.
fn is_whisper_log_line(line: &str) -> bool {
    let prefixes = [
        "whisper_",
        "system_info",
        "main_",
        "load time",
        "fall time",
        "mel time",
        "sample time",
        "encode time",
        "decode time",
        "batchd time",
        "prompt time",
        "lang time",
        "whisper_print_timings",
        "ggml_",
        "init_from_file",
    ];
    if prefixes.iter().any(|p| line.starts_with(p)) {
        return true;
    }
    // Pure progress / timing tokens like "100%", "10.0%", or bare numbers.
    let no_space = line.replace(' ', "");
    if no_space.ends_with('%') && no_space.trim_end_matches('%').parse::<f64>().is_ok() {
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// OpenAI whisper CLI backend
// ---------------------------------------------------------------------------

/// Shells out to OpenAI's `whisper` Python CLI (`whisper audio.wav
/// --model turbo --output_format txt --output_dir <tmp>`), reading the
/// generated `.txt` sidecar.
pub struct OpenAIWhisperEngine {
    pub model: String,
}

impl OpenAIWhisperEngine {
    pub fn new(model: String) -> Self {
        Self { model }
    }
}

#[async_trait]
impl SttEngine for OpenAIWhisperEngine {
    async fn transcribe(&self, wav_path: &Path, _prompt: Option<&str>) -> Result<String> {
        let out_dir = wav_path.parent().unwrap_or_else(|| Path::new("."));
        let stem = wav_path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow!("invalid wav path {:?}", wav_path))?;
        let status = tokio::process::Command::new("whisper")
            .arg(wav_path)
            .arg("--model")
            .arg(&self.model)
            .arg("--output_format")
            .arg("txt")
            .arg("--output_dir")
            .arg(out_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .status()
            .await
            .context("spawning `whisper` CLI")?;
        if !status.success() {
            return Err(anyhow!("`whisper` CLI failed (status {status})"));
        }
        // `--output_format txt` writes exactly `<stem>.txt` into `out_dir`
        // (the WAV's parent, i.e. the temp dir). Read it, then remove it so the
        // sidecar doesn't leak alongside the WAV. Cleanup is fail-soft and runs
        // on the read-error path too.
        let txt = whisper_txt_artifact(out_dir, stem);
        let result = std::fs::read_to_string(&txt)
            .with_context(|| format!("reading whisper output {:?}", txt))
            .map(|s| s.trim().to_string());
        super::cleanup_temp_file(&txt);
        result
    }

    fn name(&self) -> &str {
        "openai-whisper"
    }
}

/// The single artifact the `whisper` Python CLI writes under our
/// `--output_format txt --output_dir <out_dir>` invocation: `<stem>.txt`. Pure,
/// so the cleanup path can be unit-tested without the CLI.
fn whisper_txt_artifact(out_dir: &Path, stem: &str) -> PathBuf {
    out_dir.join(format!("{stem}.txt"))
}

// ---------------------------------------------------------------------------
// Arbitrary command backend (wav -> text)
// ---------------------------------------------------------------------------

/// Runs an arbitrary user command: `argv + [wav_path]`, transcript = stdout.
/// Lets users wire any wav→text pipeline (local model, rule-based script, …).
pub struct CommandEngine {
    pub argv: Vec<String>,
}

#[async_trait]
impl SttEngine for CommandEngine {
    async fn transcribe(&self, wav_path: &Path, _prompt: Option<&str>) -> Result<String> {
        let (program, rest) = self
            .argv
            .split_first()
            .ok_or_else(|| anyhow!("stt.command must be a non-empty argv"))?;
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(rest).arg(wav_path);
        let output = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .with_context(|| format!("spawning stt command {:?}", self.argv))?;
        if !output.status.success() {
            return Err(anyhow!(
                "stt command failed (status {}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn name(&self) -> &str {
        "command"
    }
}

// ---------------------------------------------------------------------------
// Cloud API backend (OpenAI / ZAI audio transcriptions)
// ---------------------------------------------------------------------------

/// POSTs the WAV as multipart to an OpenAI-compatible
/// `/audio/transcriptions` endpoint. Used by the `openai-api` / `zai-api`
/// engines. Not unit-tested live (network boundary).
pub struct ApiEngine {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

#[async_trait]
impl SttEngine for ApiEngine {
    async fn transcribe(&self, wav_path: &Path, _prompt: Option<&str>) -> Result<String> {
        let url = format!(
            "{}/audio/transcriptions",
            self.base_url.trim_end_matches('/')
        );
        let bytes = std::fs::read(wav_path)
            .with_context(|| format!("reading wav for transcription {:?}", wav_path))?;
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name("dictation.wav")
            .mime_str("audio/wav")?;
        let form = reqwest::multipart::Form::new()
            .text("model", self.model.clone())
            .part("file", part);
        let client = reqwest::Client::new();
        let resp = client
            .post(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", self.api_key),
            )
            .multipart(form)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!("transcription API {status} failed: {body}"));
        }
        let v: serde_json::Value = resp.json().await.context("parsing transcription JSON")?;
        Ok(v.get("text")
            .and_then(|t| t.as_str())
            .ok_or_else(|| anyhow!("transcription response missing `text`"))?
            .trim()
            .to_string())
    }

    fn name(&self) -> &str {
        "api"
    }
}

/// Resolve the `api_key_env` to its value (if set).
pub fn resolve_api_key(cfg: &ApiSttConfig) -> Result<String> {
    cfg.api_key_env
        .as_deref()
        .and_then(|v| std::env::var(v).ok())
        .ok_or_else(|| anyhow!("no API key for stt api engine (api_key_env not set or empty)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whisper_args_basic() {
        let args = whisper_cpp_args(
            Path::new("/bin/whisper-cli"),
            Path::new("/m/ggml.bin"),
            Path::new("/tmp/a.wav"),
            "auto",
            None,
        );
        assert_eq!(
            args,
            vec![
                "/bin/whisper-cli",
                "-m",
                "/m/ggml.bin",
                "-l",
                "auto",
                "-nt",
                "-np",
                "-f",
                "/tmp/a.wav",
            ]
        );
    }

    #[test]
    fn parse_handles_inline_timestamp_and_text() {
        // Real whisper-cli format: timestamp and text on the SAME line.
        let stdout = "[00:00:00.000 --> 00:00:07.000]   Summarize the code in this branch.";
        assert_eq!(
            parse_whisper_output(stdout),
            "Summarize the code in this branch."
        );
    }

    #[test]
    fn whisper_args_with_prompt() {
        let args = whisper_cpp_args(
            Path::new("whisper-cli"),
            Path::new("/m.bin"),
            Path::new("/a.wav"),
            "en",
            Some("Topics: Rust, Claude."),
        );
        assert!(args.contains(&"--prompt".to_string()));
        assert!(args.contains(&"Topics: Rust, Claude.".to_string()));
    }

    #[test]
    fn parse_segments_extracts_text_only() {
        let stdout = "\
whisper_init_from_file_with_params_no_state: loading model
system_info: n_threads = 4
00:00:00.000 --> 00:00:01.500
  Hello world

00:00:01.500 --> 00:00:03.000
  this is a test

whisper_print_timings: ...
load time: 123 ms
";
        let text = parse_whisper_output(stdout);
        assert_eq!(text, "Hello world this is a test");
    }

    #[test]
    fn parse_strips_progress_lines() {
        let stdout = "\
00:00:00.000 --> 00:00:01.000
  mercy

100%
whisper_print_timings: done
";
        assert_eq!(parse_whisper_output(stdout), "mercy");
    }

    #[test]
    fn parse_no_markers_plain_text() {
        // -nt mode: plain text + log noise.
        let stdout = "\
whisper_init: loading
just the raw transcript here
system_info: threads
";
        assert_eq!(parse_whisper_output(stdout), "just the raw transcript here");
    }

    #[test]
    fn parse_empty_output() {
        assert_eq!(parse_whisper_output(""), "");
        assert_eq!(parse_whisper_output("\n \n"), "");
    }

    #[test]
    fn command_engine_runs_real_fixture() {
        // Fixture command (no mic / no network): the appended wav path
        // becomes `$0` for `sh -c`, which the script ignores, so stdout is a
        // fixed transcript — proving the wav-arg boundary without a mic.
        let engine = CommandEngine {
            argv: vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo fixture transcript".to_string(),
            ],
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(engine.transcribe(Path::new("/tmp/ignored.wav"), None))
            .unwrap();
        assert_eq!(out, "fixture transcript");
    }

    #[test]
    fn command_engine_missing_program_errors() {
        let engine = CommandEngine {
            argv: vec!["this-binary-does-not-exist-12345".to_string()],
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(
            rt.block_on(engine.transcribe(Path::new("/tmp/x.wav"), None))
                .is_err()
        );
    }

    #[test]
    fn whisper_txt_artifact_is_stem_dot_txt_in_out_dir() {
        let p = whisper_txt_artifact(Path::new("/tmp/out"), "rustbucket-dictation-1-0");
        assert_eq!(p, PathBuf::from("/tmp/out/rustbucket-dictation-1-0.txt"));
    }

    #[test]
    fn whisper_artifact_is_cleaned_up() {
        // Simulate the sidecar the `whisper` CLI would leave, then verify the
        // fail-soft cleanup removes exactly it.
        let dir = tempfile::tempdir().unwrap();
        let stem = "rustbucket-dictation-4242-0";
        let txt = whisper_txt_artifact(dir.path(), stem);
        std::fs::write(&txt, "transcript body").unwrap();
        assert!(txt.exists());

        super::super::cleanup_temp_file(&txt);
        assert!(!txt.exists(), "whisper .txt sidecar removed");
        // Fail-soft: a second removal of the now-missing file is a no-op.
        super::super::cleanup_temp_file(&txt);
    }

    #[test]
    fn log_line_heuristic() {
        assert!(is_whisper_log_line(
            "whisper_init_from_file_with_params_no_state: x"
        ));
        assert!(is_whisper_log_line("load time: 10 ms"));
        assert!(is_whisper_log_line("100%"));
        assert!(is_whisper_log_line("ggml_new_cpu_backend"));
        assert!(!is_whisper_log_line("Hello world"));
        assert!(!is_whisper_log_line("this is a test"));
    }
}
