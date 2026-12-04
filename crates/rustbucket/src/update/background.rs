//! The daemon's update check. Every `rb.opt.update.interval` it fetches the
//! channel's manifest; what it does with a newer build is
//! `rb.opt.update.apply`:
//!
//! - `notify`: tell the clients (`update.available`);
//! - `stage` (the default): also download and verify it into
//!   `<data dir>/updates/<sequence>/` (`update.staged`);
//! - `auto`: also install it and let the daemon move onto it at its next
//!   idle window (`update.installed`, then a swap).
//!
//! Both options come from the user's own config, never a project's. A
//! failure, offline included, stays silent. What the check found is in
//! `<cache dir>/update.json` for display.

use super::install;
use super::release::Fetcher;
use super::source;
use anyhow::{Context, Result};
use rb_daemon::control::{self, PendingSwap, SwapKind, SwapRequest};
use rb_engine::SharedApp;
use rb_ipc::swap::UpdateEvent;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long after the daemon starts the first check may run.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(60);

/// How often a daemon whose checks are off looks at the option again.
const OFF_POLL: Duration = Duration::from_secs(3600);

/// `<cache dir>/update.json`: what the last check found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRecord {
    /// Unix seconds.
    pub checked_at: u64,
    pub current: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available: Option<Available>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Available {
    pub sequence: u64,
    pub version: String,
    #[serde(default)]
    pub changes: Vec<String>,
    /// `available`, `staged` or `installed`.
    pub state: String,
}

pub fn record_path(cache: &Path) -> PathBuf {
    cache.join("update.json")
}

/// Run the check for as long as the daemon runs.
pub fn spawn(app: SharedApp, data: PathBuf, cache: PathBuf) {
    if crate::version::CHANNEL == "dev" || crate::version::package_manager().is_some() {
        return;
    }
    let app = std::sync::Arc::downgrade(&app);
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_AFTER).await;
        loop {
            let Some(engine) = app.upgrade() else {
                return;
            };
            let options = engine.update_options();
            let Some(every) = options.interval.every() else {
                drop(engine);
                tokio::time::sleep(OFF_POLL).await;
                continue;
            };
            let last = control::read_json::<CheckRecord>(&record_path(&cache))
                .ok()
                .flatten()
                .map_or(0, |record| record.checked_at);
            let due = last + every.as_secs();
            let now = rb_schema::transcript::now_unix();
            if now < due {
                drop(engine);
                tokio::time::sleep(Duration::from_secs((due - now).min(every.as_secs()))).await;
                continue;
            }
            if let Err(error) = check(&engine, &data, &cache, &options.apply).await {
                tracing::debug!(error = %format!("{error:#}"), "update check failed");
                // Silent, and not again before the interval.
                let record = CheckRecord {
                    checked_at: now,
                    current: crate::version::sequence(),
                    available: None,
                };
                let _ = control::write_json(&record_path(&cache), &record);
            }
            drop(engine);
            tokio::time::sleep(every.min(Duration::from_secs(24 * 3600))).await;
        }
    });
}

/// One check: find a newer build and do what `apply` says with it.
async fn check(app: &SharedApp, data: &Path, cache: &Path, apply: &str) -> Result<()> {
    let resolved = source::Inputs::of_process(data, None, None)?.resolve()?;
    let fetcher = Fetcher::new()?;
    let manifest = fetcher.manifest(&resolved, None).await?;
    let current = crate::version::sequence();
    let mut record = CheckRecord {
        checked_at: rb_schema::transcript::now_unix(),
        current,
        available: None,
    };
    let newer = current.is_none_or(|current| manifest.sequence > current)
        && !install::bad_sequences(data).contains(&manifest.sequence);
    if !newer {
        control::write_json(&record_path(cache), &record)?;
        return Ok(());
    }
    let mut available = Available {
        sequence: manifest.sequence,
        version: manifest.version.clone(),
        changes: manifest.changes.clone(),
        state: "available".into(),
    };
    record.available = Some(available.clone());
    control::write_json(&record_path(cache), &record)?;
    app.announce_update(UpdateEvent::Available {
        from_sequence: current,
        to_sequence: manifest.sequence,
        version: manifest.version.clone(),
        changes: manifest.changes.clone(),
    })
    .await;
    if apply == "notify" {
        return Ok(());
    }
    let staged =
        install::stage(&fetcher, &resolved, manifest, data, crate::version::TARGET).await?;
    available.state = "staged".into();
    record.available = Some(available.clone());
    control::write_json(&record_path(cache), &record)?;
    app.announce_update(UpdateEvent::Staged {
        sequence: staged.manifest.sequence,
        version: staged.manifest.version.clone(),
    })
    .await;
    if !installs_automatically(apply, data) {
        return Ok(());
    }
    let binary = install_target(data)?;
    let sha256 = rb_daemon::handoff::binary_sha256(&staged.binary)?;
    install::install(&staged.binary, &binary)?;
    available.state = "installed".into();
    record.available = Some(available);
    control::write_json(&record_path(cache), &record)?;
    app.announce_update(UpdateEvent::Installed {
        from_sequence: current,
        to_sequence: staged.manifest.sequence,
        version: staged.manifest.version.clone(),
    })
    .await;
    // The daemon moves onto it at its next idle window.
    control::write_json(
        &control::pending_path(data),
        &PendingSwap {
            request: SwapRequest {
                binary: binary.clone(),
                kind: SwapKind::Update {
                    install: binary,
                    sequence: Some(staged.manifest.sequence),
                },
            },
            sha256,
            since: rb_schema::transcript::now_unix(),
        },
    )?;
    Ok(())
}

/// The binary an automatic update replaces: the one the installer recorded.
/// A daemon may run from a copy a swap retained, which is not it.
fn install_target(data: &Path) -> Result<PathBuf> {
    source::Record::read(data)?
        .and_then(|record| record.install)
        .context("no installer record names the installed binary; `rustbucket update` installs it")
}

/// Whether a check installs what it staged: `apply = "auto"`, and no build
/// the owner picked by hand (`--rollback`, `--to`) holds until a plain update.
fn installs_automatically(apply: &str, data: &Path) -> bool {
    apply == "auto" && !install::held(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Regression guard for the hold: an automatic install would undo the
    // owner's rollback at the next check.
    #[test]
    fn a_build_picked_by_hand_holds_automatic_installs_until_a_plain_update() {
        let data = rb_testing::TestDir::new();
        assert!(installs_automatically("auto", &data));
        assert!(!installs_automatically("stage", &data));
        install::hold(&data, "rollback").unwrap();
        assert!(!installs_automatically("auto", &data));
        install::release_hold(&data);
        assert!(installs_automatically("auto", &data));
    }
}
