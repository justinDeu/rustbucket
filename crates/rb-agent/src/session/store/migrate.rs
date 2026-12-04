//! The one-time move from the layout before the session directories.
//!
//! That layout kept `sessions/<id>.jsonl` (or `sessions/<id>.json` before
//! the log existed, with `<id>.json.bak` after a conversion), the tool
//! output in `<data>/tool_outputs/<id>/` and the plan in
//! `<data>/plans/<id>/plan.md`. Each session's pieces go into
//! `sessions/<workspace key>/<id>/`, the log last, so a session that was
//! moved only in part moves the rest on the next start. After the move
//! nothing in the store reads the old names.

use super::{SessionStore, is_valid_id, lock, new_log};
use crate::session::SessionRecord;
use crate::session::layout::{
    self, IMPORTED_FILE, LOG_FILE, PLAN_DIR, SUPERSEDED_FILE, TOOL_OUTPUT_DIR,
};
use crate::session::log;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What an earlier version left for one id in the sessions directory.
#[derive(Default)]
struct Flat {
    log: Option<PathBuf>,
    /// The single-file session of the format before the log.
    legacy: Option<PathBuf>,
    /// `<id>.json.bak`, `<id>.json.bak1`: originals kept when a single-file
    /// session was converted.
    backups: Vec<PathBuf>,
}

impl SessionStore {
    /// Move every session found in the old layout. Failures are logged and
    /// leave the session where it was for the next start.
    pub(super) async fn migrate_flat(&self) {
        let store = self.clone();
        match tokio::task::spawn_blocking(move || store.migrate_blocking()).await {
            Ok((moved, failed)) => {
                // Logged here and not on the blocking thread, one warning for
                // each file left behind: the listing never shows it.
                for (id, error) in failed {
                    tracing::warn!(session_id = %id, error = %format!("{error:#}"), "could not move the session into its directory");
                }
                if moved > 0 {
                    tracing::info!(
                        moved,
                        "moved sessions into the per-session directory layout"
                    )
                }
            }
            Err(e) => tracing::warn!(error = %e, "the session layout migration did not finish"),
        }
    }

    fn migrate_blocking(&self) -> (usize, Vec<(String, anyhow::Error)>) {
        let Ok(read) = std::fs::read_dir(&self.sessions_dir) else {
            return (0, Vec::new());
        };
        let mut found: BTreeMap<String, Flat> = BTreeMap::new();
        for entry in read.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|n| !n.starts_with('.')) else {
                continue;
            };
            if let Some(id) = name.strip_suffix(".jsonl") {
                found.entry(id.to_string()).or_default().log = Some(entry.path());
            } else if let Some(id) = name.strip_suffix(".json") {
                found.entry(id.to_string()).or_default().legacy = Some(entry.path());
            } else if let Some((id, _)) = name.split_once(".json.bak") {
                found
                    .entry(id.to_string())
                    .or_default()
                    .backups
                    .push(entry.path());
            }
        }
        let mut moved = 0;
        let mut failed = Vec::new();
        for (id, flat) in found {
            if !is_valid_id(&id) || (flat.log.is_none() && flat.legacy.is_none()) {
                continue;
            }
            match self.migrate_one(&id, &flat) {
                Ok(()) => moved += 1,
                Err(e) => failed.push((id, e)),
            }
        }
        (moved, failed)
    }

    fn migrate_one(&self, id: &str, flat: &Flat) -> Result<()> {
        let mut converted: Option<SessionRecord> = None;
        let working_dir = match (&flat.log, &flat.legacy) {
            (Some(path), _) => {
                let bytes = std::fs::read(path).with_context(|| path.display().to_string())?;
                // A log without a readable header is moved too, under the
                // no-workspace key, so the old layout is empty afterwards
                // and the listing reports it as unreadable.
                log::header_working_dir(&bytes).flatten()
            }
            (None, Some(path)) => {
                let json =
                    std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
                let record = parse_legacy(id, &json)
                    .with_context(|| format!("{} is not a readable session", path.display()))?;
                let dir = record.working_dir.clone();
                converted = Some(record);
                dir
            }
            (None, None) => return Ok(()),
        };
        let dir = self
            .sessions_dir
            .join(layout::workspace_key(working_dir.as_deref()))
            .join(id);
        // Held while the pieces move, so a second process starting now
        // leaves this session to the first.
        let _lock = lock::acquire_blocking(&dir, id)?;

        if let Some(base) = &self.legacy.tool_outputs {
            move_if_absent(&base.join(id), &dir.join(TOOL_OUTPUT_DIR))?;
        }
        if let Some(base) = &self.legacy.plans {
            move_if_absent(&base.join(id), &dir.join(PLAN_DIR))?;
        }
        if let Some(record) = &converted
            && !dir.join(LOG_FILE).exists()
        {
            let tmp = dir.join(format!("{LOG_FILE}.tmp"));
            std::fs::write(&tmp, new_log(record)).context("write the converted log")?;
            std::fs::rename(&tmp, dir.join(LOG_FILE))?;
        }
        for original in flat.legacy.iter().chain(&flat.backups) {
            let to = free_name(&dir, IMPORTED_FILE);
            std::fs::rename(original, to)
                .with_context(|| format!("keep {}", original.display()))?;
        }
        if let Some(path) = &flat.log {
            place_flat_log(id, path, &dir)?;
        }
        self.place_at(id, &dir);
        Ok(())
    }
}

/// A session file of the format before the log.
fn parse_legacy(session_id: &str, json: &str) -> Result<SessionRecord> {
    let mut record: SessionRecord = serde_json::from_str(json)?;
    // The file name is the id. Trusting the id inside would let one file
    // save over another.
    record.id = session_id.to_string();
    Ok(record)
}

/// Put a flat log in the session's directory. When the directory has a log
/// already, an older daemon is still writing the flat file: it rewrites the
/// whole session there after the first move took the file from under it. The
/// log with more messages (then the later update) stays as `log.jsonl`, the
/// other is kept as `superseded.jsonl`. Either way the flat name is empty
/// afterwards, and the next move finds the next rewrite.
fn place_flat_log(id: &str, flat: &Path, dir: &Path) -> Result<()> {
    let log_path = dir.join(LOG_FILE);
    if !log_path.exists() {
        return std::fs::rename(flat, &log_path)
            .with_context(|| format!("move {}", flat.display()));
    }
    let progress = |path: &Path| {
        let bytes = std::fs::read(path).ok()?;
        let record = log::replay(id, &bytes).ok()?.record;
        Some((record.messages.len(), record.updated_at))
    };
    // A flat log that cannot be read never replaces one that can.
    let flat_wins = match (progress(flat), progress(&log_path)) {
        (Some(flat), Some(kept)) => flat > kept,
        (Some(_), None) => true,
        (None, _) => false,
    };
    let aside = free_name(dir, SUPERSEDED_FILE);
    if flat_wins {
        std::fs::rename(&log_path, &aside)
            .with_context(|| format!("set aside {}", log_path.display()))?;
        std::fs::rename(flat, &log_path).with_context(|| format!("move {}", flat.display()))
    } else {
        std::fs::rename(flat, &aside).with_context(|| format!("set aside {}", flat.display()))
    }
}

/// Rename `from` to `to` unless there is nothing at `from` or something at
/// `to`.
fn move_if_absent(from: &Path, to: &Path) -> Result<()> {
    if !from.exists() || to.exists() {
        return Ok(());
    }
    std::fs::rename(from, to).with_context(|| format!("move {}", from.display()))
}

/// `name`, or `name.1`, `name.2`... in `dir`: the first that is not taken.
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    (1..)
        .map(|n| dir.join(format!("{name}.{n}")))
        .find(|p| !p.exists())
        .expect("an unbounded range has a free name")
}
