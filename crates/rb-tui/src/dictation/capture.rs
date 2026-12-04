//! Microphone capture → 16 kHz mono WAV.
//!
//! Mirrors the proven pipeline (`ffmpeg -f pulse -i default -ar 16000 -ac 1`)
//! running in a background tokio task. The arg construction is pure and
//! unit-tested; only the live `ffmpeg` spawn is the non-tested boundary.

use anyhow::{Context, Result, anyhow};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::config::CaptureConfig;

/// Build the `ffmpeg` capture argv for `config` writing to `wav`. Pure.
///
/// `ffmpeg -y -hide_banner -loglevel warning -f pulse -i <device>
///  -ar <rate> -ac 1 -t <max_seconds> <wav>`
///
/// `-t` enforces the configured hard recording cap: ffmpeg stops on its
/// own (finalizing the WAV header) once `max_seconds` have been captured.
/// A cap of `0` is treated as "no cap" and omits `-t`.
pub fn ffmpeg_capture_args(config: &CaptureConfig, wav: &Path) -> Vec<String> {
    let mut args = vec![
        "ffmpeg".to_string(),
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "warning".to_string(),
        "-f".to_string(),
        "pulse".to_string(),
        "-i".to_string(),
        config.device.clone(),
        "-ar".to_string(),
        config.sample_rate.to_string(),
        "-ac".to_string(),
        "1".to_string(),
    ];
    if config.max_seconds > 0 {
        args.push("-t".to_string());
        args.push(config.max_seconds.to_string());
    }
    args.push(wav.to_string_lossy().into_owned());
    args
}

/// Build the mic-probe argv: a short capture run through the `volumedetect`
/// filter to a null sink. Pure.
///
/// `ffmpeg -hide_banner -f pulse -i <device> -t <dur> -af volumedetect
///  -f null -`
pub fn ffmpeg_probe_args(config: &CaptureConfig, duration_secs: f32) -> Vec<String> {
    vec![
        "ffmpeg".to_string(),
        "-hide_banner".to_string(),
        "-f".to_string(),
        "pulse".to_string(),
        "-i".to_string(),
        config.device.clone(),
        "-t".to_string(),
        format!("{duration_secs:.2}"),
        "-af".to_string(),
        "volumedetect".to_string(),
        "-f".to_string(),
        "null".to_string(),
        "-".to_string(),
    ]
}

/// Owned ffmpeg recording. Stop it to finalize the WAV and reclaim the path.
pub struct CaptureHandle {
    child: tokio::process::Child,
    wav: PathBuf,
    /// Set once `stop` hands the WAV to the caller, who owns it from then on.
    /// Until then the handle owns the file and removes it when dropped, so a
    /// TUI that quits mid-recording leaves nothing in the temp dir.
    handed_off: bool,
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        if !self.handed_off {
            super::cleanup_temp_file(&self.wav);
        }
    }
}

impl CaptureHandle {
    pub fn wav_path(&self) -> &Path {
        &self.wav
    }

    /// Stop recording: send SIGINT so ffmpeg finalizes the WAV header, wait
    /// briefly, then force-kill if it hasn't exited. Returns the WAV path, or
    /// an error that surfaces ffmpeg's stderr if no WAV was produced (so a
    /// failed capture — e.g. a bad pulse source — is reported here, not as a
    /// downstream "input file not found" from whisper).
    pub async fn stop(mut self) -> Result<PathBuf> {
        // Detach stderr so we can read ffmpeg's error if the WAV is missing.
        let mut stderr = self.child.stderr.take();
        #[cfg(unix)]
        {
            if let Some(pid) = self.child.id() {
                // SIGINT lets ffmpeg flush + update chunk sizes cleanly.
                // Safe to ignore ESRCH (already gone).
                unsafe {
                    let _ = libc::kill(pid as i32, libc::SIGINT);
                }
            }
        }
        // Give ffmpeg a moment to finalize, then escalate to SIGKILL.
        let finalized = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        if finalized.is_err() {
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
        if self.wav.exists() {
            self.handed_off = true;
            return Ok(self.wav.clone());
        }
        // No WAV: surface ffmpeg's first meaningful stderr line.
        let mut buf = String::new();
        if let Some(s) = stderr.as_mut() {
            use tokio::io::AsyncReadExt;
            let _ =
                tokio::time::timeout(Duration::from_millis(500), s.read_to_string(&mut buf)).await;
        }
        let first = buf
            .lines()
            .find(|l| {
                let t = l.trim();
                !t.is_empty() && !t.starts_with("Usage")
            })
            .unwrap_or("ffmpeg produced no output (is the pulse source available?)");
        Err(anyhow!("recording failed: {first}"))
    }

    /// Abort without keeping the output (recording cancelled).
    pub async fn abort(mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

/// Start recording into `wav`. Returns a handle to stop/abort later.
pub fn start_capture(config: &CaptureConfig, wav: &Path) -> Result<CaptureHandle> {
    let args = ffmpeg_capture_args(config, wav);
    let (program, rest) = args
        .split_first()
        .ok_or_else(|| anyhow!("empty capture command"))?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(rest)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        // Backstop: if the handle is dropped without stop()/abort() (e.g. the
        // TUI quits mid-recording), the tokio runtime kills the child rather
        // than leaving an orphaned ffmpeg recording the mic forever.
        .kill_on_drop(true);
    let child = cmd.spawn().with_context(|| {
        format!(
            "spawning ffmpeg (is it installed + is pulse source {:?} available?)",
            config.device
        )
    })?;
    Ok(CaptureHandle {
        child,
        wav: wav.to_path_buf(),
        handed_off: false,
    })
}

/// Mic level probe result.
#[derive(Clone, Debug, Default)]
pub struct MicStatus {
    pub mean_db: Option<f32>,
    pub max_db: Option<f32>,
    /// True when the mean level is below the configured mute threshold.
    pub muted: bool,
}

/// Probe the mic for `duration_secs`, returning its level. Advisory — used to
/// warn before a silent recording, not to hard-block.
pub async fn probe_mic(config: &CaptureConfig, duration_secs: f32) -> Result<MicStatus> {
    let args = ffmpeg_probe_args(config, duration_secs);
    let (program, rest) = args
        .split_first()
        .ok_or_else(|| anyhow!("empty probe command"))?;
    let output = tokio::process::Command::new(program)
        .args(rest)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .context("spawning ffmpeg probe")?;
    // volumedetect prints to stderr.
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(parse_volumedetect(&stderr, config.mute_threshold_db))
}

/// Parse ffmpeg `volumedetect` stderr lines into a [`MicStatus`]. Pure.
pub fn parse_volumedetect(stderr: &str, mute_threshold_db: f32) -> MicStatus {
    let mut mean_db: Option<f32> = None;
    let mut max_db: Option<f32> = None;
    for line in stderr.lines() {
        // ffmpeg prints `mean_volume:` / `max_volume:` possibly prefixed by a
        // `[parsed_volumedetect @ 0x...]` tag, so match anywhere on the line.
        if let Some(idx) = line.find("mean_volume:") {
            mean_db = parse_db(&line[idx + "mean_volume:".len()..]);
        } else if let Some(idx) = line.find("max_volume:") {
            max_db = parse_db(&line[idx + "max_volume:".len()..]);
        }
    }
    let muted = match mean_db {
        Some(m) => m < mute_threshold_db,
        None => false,
    };
    MicStatus {
        mean_db,
        max_db,
        muted,
    }
}

fn parse_db(s: &str) -> Option<f32> {
    s.trim().trim_end_matches("dB").trim().parse::<f32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> CaptureConfig {
        CaptureConfig {
            backend: "ffmpeg".to_string(),
            device: "default".to_string(),
            sample_rate: 16_000,
            max_seconds: 600,
            mute_threshold_db: -80.0,
        }
    }

    /// A handle over a stand-in recorder that writes `wav` and sleeps.
    fn recording(wav: &Path) -> CaptureHandle {
        std::fs::write(wav, b"RIFF").unwrap();
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep");
        CaptureHandle {
            child,
            wav: wav.to_path_buf(),
            handed_off: false,
        }
    }

    #[tokio::test]
    async fn a_recording_dropped_mid_capture_removes_its_wav() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("rustbucket-dictation-1-0.wav");
        drop(recording(&wav));
        assert!(!wav.exists(), "the quit left the recording behind");
    }

    #[tokio::test]
    async fn a_stopped_recording_hands_its_wav_to_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("rustbucket-dictation-1-1.wav");
        let kept = recording(&wav).stop().await.unwrap();
        assert_eq!(kept, wav);
        assert!(wav.exists(), "stop must leave the WAV for the pipeline");
    }

    #[test]
    fn capture_args_match_proven_pipeline() {
        let args = ffmpeg_capture_args(&cfg(), Path::new("/tmp/d.wav"));
        // -f pulse -i default -ar 16000 -ac 1
        let joined = args.join(" ");
        assert!(joined.contains("-f pulse -i default"), "joined={joined}");
        assert!(joined.contains("-ar 16000"), "joined={joined}");
        assert!(joined.contains("-ac 1"), "joined={joined}");
        assert!(joined.ends_with("/tmp/d.wav"));
        assert!(joined.contains("-y"), "should overwrite");
        assert!(
            joined.contains("-t 600"),
            "max_seconds must be enforced via -t: joined={joined}"
        );
    }

    #[test]
    fn capture_args_enforce_max_seconds_cap() {
        let mut c = cfg();
        c.max_seconds = 42;
        let joined = ffmpeg_capture_args(&c, Path::new("o.wav")).join(" ");
        assert!(joined.contains("-t 42"), "joined={joined}");
        // The cap must precede the output path so ffmpeg applies it to the
        // output duration.
        assert!(joined.ends_with("-t 42 o.wav"), "joined={joined}");
    }

    #[test]
    fn capture_args_zero_max_seconds_means_no_cap() {
        let mut c = cfg();
        c.max_seconds = 0;
        let joined = ffmpeg_capture_args(&c, Path::new("o.wav")).join(" ");
        assert!(!joined.contains("-t "), "joined={joined}");
    }

    #[test]
    fn capture_args_honor_device_and_rate() {
        let mut c = cfg();
        c.device = "alsa_input.pci".to_string();
        c.sample_rate = 8000;
        let joined = ffmpeg_capture_args(&c, Path::new("o.wav")).join(" ");
        assert!(joined.contains("-i alsa_input.pci"));
        assert!(joined.contains("-ar 8000"));
    }

    #[test]
    fn probe_args_use_volumedetect_to_null() {
        let joined = ffmpeg_probe_args(&cfg(), 0.5).join(" ");
        assert!(joined.contains("-af volumedetect"));
        assert!(joined.contains("-f null -"));
        assert!(joined.contains("-t 0.50"));
    }

    #[test]
    fn parse_volumedetect_extracts_levels() {
        let stderr = "\
Input #0, pulse, from 'default':
Duration: 00:00:00.50
[parsed_volumedetect] mean_volume: -32.4 dB
[parsed_volumedetect] max_volume: -12.1 dB
";
        let s = parse_volumedetect(stderr, -80.0);
        assert_eq!(s.mean_db, Some(-32.4));
        assert_eq!(s.max_db, Some(-12.1));
        assert!(!s.muted, "mean -32 > threshold -80 => not muted");
    }

    #[test]
    fn parse_volumedetect_muted_below_threshold() {
        let stderr = "[parsed_volumedetect] mean_volume: -91.0 dB\n";
        let s = parse_volumedetect(stderr, -80.0);
        assert!(s.muted, "mean -91 < threshold -80 => muted");
    }

    #[test]
    fn parse_volumedetect_missing_is_not_muted() {
        let s = parse_volumedetect("no volume info here", -80.0);
        assert!(s.mean_db.is_none());
        assert!(!s.muted);
    }
}
