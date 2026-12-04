//! Caller-owned inspection runtime. It never connects to a daemon or discovers user config.
use super::headless::HeadlessUi;
use crate::{
    keymap::KeyChord,
    lua::{Bundle, UiPluginSources},
};
use anyhow::Result;
use rb_ipc::{ServerEvent, ui_inspection::UiFrame};
use serde::Deserialize;

fn snapshot_config(
    source: &std::path::Path,
    dest: &std::path::Path,
    bytes: &mut u64,
) -> Result<()> {
    fn copy(
        source: &std::path::Path,
        dest: &std::path::Path,
        bytes: &mut u64,
        depth: usize,
    ) -> Result<()> {
        anyhow::ensure!(depth <= 32, "fixture config exceeds 32 directory levels");
        let meta = std::fs::symlink_metadata(source)?;
        anyhow::ensure!(
            !meta.file_type().is_symlink(),
            "fixture config symlinks are unsupported: {}",
            source.display()
        );
        if meta.is_dir() {
            std::fs::create_dir(dest)?;
            for entry in std::fs::read_dir(source)? {
                let entry = entry?;
                anyhow::ensure!(
                    depth != 0 || entry.file_name() != "plugins",
                    "fixture config plugins/ is unsupported; only bundled UI plugin sources are available"
                );
                copy(
                    &entry.path(),
                    &dest.join(entry.file_name()),
                    bytes,
                    depth + 1,
                )?;
            }
        } else {
            anyhow::ensure!(
                meta.is_file(),
                "fixture config requires regular files: {}",
                source.display()
            );
            *bytes = bytes.saturating_add(meta.len());
            anyhow::ensure!(
                *bytes <= 16 * 1024 * 1024,
                "fixture config snapshot exceeds 16 MiB"
            );
            std::fs::copy(source, dest)?;
        }
        Ok(())
    }
    copy(source, dest, bytes, 0)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameToken {
    pub instance_id: u64,
    pub frame_id: u64,
    pub action_id: u64,
}

/// Only fixture operations: no live target, filesystem query, or eval operation.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum FixtureRequest {
    Frame {},
    Resize {
        expected: FrameToken,
        width: u16,
        height: u16,
    },
    Key {
        expected: FrameToken,
        key: String,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default)]
        shift: bool,
    },
    Paste {
        expected: FrameToken,
        text: String,
    },
    Event {
        expected: FrameToken,
        event: Box<ServerEvent>,
    },
    Close {
        expected: FrameToken,
    },
}

/// A host seam for config tooling, using the same input handlers and draw path as the TUI.
/// The root and the responder are dropped with the runtime, including on errors.
pub struct FixtureUi {
    ui: Option<HeadlessUi>,
    _root: tempfile::TempDir,
    actions: usize,
    started: bool,
    /// The errors the runtime had when it closed.
    closed_errors: Vec<String>,
}

impl FixtureUi {
    pub fn new(bundle: Bundle, size: (u16, u16), config_source: Option<&str>) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let config_dir = root.path().join("config");
        std::fs::create_dir(&config_dir)?;
        std::fs::create_dir(root.path().join("data"))?;
        if let Some(source) = config_source {
            anyhow::ensure!(source.len() <= 65536, "fixture UI config exceeds 64 KiB");
            std::fs::write(config_dir.join("init.lua"), source)?;
        }
        let plugins = UiPluginSources {
            bundle,
            config_dir: config_dir.clone(),
        }
        .bundled();
        let ui = HeadlessUi::new(plugins, bundle, config_dir, size)?;
        Ok(Self {
            ui: Some(ui),
            _root: root,
            actions: 0,
            started: false,
            closed_errors: Vec::new(),
        })
    }

    /// Snapshot a nominated trusted directory, preserving helpers and after files.
    /// Symlinks and non-bundled plugin sources are refused rather than omitted.
    pub fn from_config_dir(
        bundle: Bundle,
        size: (u16, u16),
        dir: &std::path::Path,
    ) -> Result<Self> {
        anyhow::ensure!(
            dir.is_dir(),
            "fixture config directory does not exist: {}",
            dir.display()
        );
        let root = tempfile::tempdir()?;
        let config_dir = root.path().join("config");
        snapshot_config(dir, &config_dir, &mut 0)?;
        std::fs::create_dir(root.path().join("data"))?;
        let plugins = UiPluginSources {
            bundle,
            config_dir: config_dir.clone(),
        }
        .bundled();
        let ui = HeadlessUi::new(plugins, bundle, config_dir, size)?;
        Ok(Self {
            ui: Some(ui),
            _root: root,
            actions: 0,
            started: false,
            closed_errors: Vec::new(),
        })
    }

    /// The Error diagnostics the config left, as the real UI would show
    /// them: one line each. The UI runs with them, so a caller that wants
    /// the config refused (a tool that checks a config) reads this and fails
    /// itself.
    pub fn error_diagnostics(&self) -> Vec<String> {
        match &self.ui {
            Some(ui) => errors_of(ui),
            None => self.closed_errors.clone(),
        }
    }

    /// Each mutation consumes a current token and returns its completed frame.
    /// Repeating a submit with the same token is refused before input is handled.
    pub async fn apply(&mut self, request: FixtureRequest) -> Result<Option<UiFrame>> {
        let ui = self
            .ui
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("fixture is closed"))?;
        if !self.started {
            ui.start().await?;
            self.started = true;
        }
        let expected = match &request {
            FixtureRequest::Frame {} => None,
            FixtureRequest::Resize { expected, .. }
            | FixtureRequest::Key { expected, .. }
            | FixtureRequest::Paste { expected, .. }
            | FixtureRequest::Event { expected, .. }
            | FixtureRequest::Close { expected } => Some(expected),
        };
        if let Some(token) = expected {
            ui.check_frame(token.instance_id, token.frame_id, token.action_id)?;
            anyhow::ensure!(self.actions < 1024, "fixture action limit reached");
            self.actions += 1;
        }
        match request {
            FixtureRequest::Frame {} => {}
            FixtureRequest::Resize { width, height, .. } => {
                ui.resize(width, height)?;
                ui.finish_effects().await?;
            }
            FixtureRequest::Key {
                key,
                ctrl,
                alt,
                shift,
                ..
            } => {
                anyhow::ensure!(key.len() <= 32, "fixture key exceeds 32 bytes");
                if ui
                    .press(&KeyChord {
                        key,
                        ctrl,
                        alt,
                        shift,
                    })
                    .await?
                {
                    self.closed_errors = errors_of(ui);
                    self.ui = None;
                    return Ok(None);
                }
            }
            FixtureRequest::Paste { text, .. } => ui.paste(&text).await?,
            FixtureRequest::Event { event, .. } => ui.receive(*event).await?,
            FixtureRequest::Close { .. } => {
                self.closed_errors = errors_of(ui);
                self.ui = None;
                return Ok(None);
            }
        }
        Ok(Some(ui.frame()?))
    }
}

fn errors_of(ui: &HeadlessUi) -> Vec<String> {
    ui.rt
        .diagnostics
        .all()
        .iter()
        .filter(|d| d.severity == crate::diagnostics::UiDiagnosticSeverity::Error)
        .map(|d| match &d.source {
            Some(source) => format!("{source}: {}", d.message),
            None => d.message.clone(),
        })
        .collect()
}
