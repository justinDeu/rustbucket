//! `rustbucket update`: fetch the channel's newest build, verify it, stage
//! it, install it over this binary, and move the running daemon onto it with
//! its sessions kept.
//!
//! It never runs Lua, and it refuses inside a process the daemon started.

pub mod background;
pub mod install;
pub mod keys;
pub mod release;
pub mod source;

use crate::cli::UpdateArgs;
use anyhow::{Context, Result, bail, ensure};
use rb_client::daemon::DaemonPaths;
use rb_daemon::control::{self, Request, SwapKind, SwapOutcome, SwapRequest};
use rb_ipc::swap::{SwapEvent, WaitItem};
use release::{Fetcher, Manifest};
use serde::Serialize;
use std::time::Duration;

/// How long `rustbucket update` waits for a swap's supervisor to end once
/// the old daemon handed over.
const SWAP_WITHIN: Duration = Duration::from_secs(300);

/// How long it waits for the TUIs to come back to the new daemon.
const REATTACH_WITHIN: Duration = Duration::from_secs(10);

/// Where the words go: plain lines, or one JSON object per line.
struct Out {
    json: bool,
}

impl Out {
    fn line(&self, text: impl AsRef<str>) {
        if !self.json {
            println!("{}", text.as_ref());
        }
    }

    fn event(&self, value: &impl Serialize) {
        if self.json
            && let Ok(line) = serde_json::to_string(value)
        {
            println!("{line}");
        }
    }
}

/// What a run did, for `--json` and the final line.
#[derive(Debug, Default, Serialize)]
struct Report {
    from_sequence: Option<u64>,
    to_sequence: Option<u64>,
    version: Option<String>,
    installed: bool,
    /// `moved`, `not_running`, `pending`, `rolled_back` or `unchanged`.
    daemon: String,
    sessions_kept: u32,
    tuis_reattached: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<String>,
}

pub async fn run(paths: DaemonPaths, args: UpdateArgs) -> Result<()> {
    crate::selfdev_mode::refuse_inside_tool(&paths.data_dir, "update")?;
    let out = Out { json: args.json };
    if let Some(manager) = crate::version::package_manager() {
        let text = format!(
            "this rustbucket is managed by {manager}: update it there, not with `rustbucket update`"
        );
        out.line(&text);
        out.event(&serde_json::json!({ "managed": manager }));
        return Ok(());
    }
    if args.rollback {
        return rollback(&paths, &out).await;
    }
    if let Some(manifest) = &args.verify_release {
        return verify_release(
            &paths,
            manifest,
            args.channel.as_deref().unwrap_or("main"),
            args.allow_older,
        );
    }
    let inputs =
        source::Inputs::of_process(&paths.data_dir, args.source.clone(), args.channel.clone())?;
    let resolved = inputs.resolve()?;
    let fetcher = Fetcher::new()?;
    if args.adopt {
        return adopt(&paths, &out, &fetcher, &resolved, args.allow_older).await;
    }
    let current = crate::version::sequence();
    let target = match &args.to {
        None => fetcher.manifest(&resolved, None).await?,
        Some(to) => pinned(&fetcher, &resolved, to).await?,
    };
    let mut report = Report {
        from_sequence: current,
        to_sequence: Some(target.sequence),
        version: Some(target.version.clone()),
        changes: target.changes.clone(),
        daemon: "unchanged".into(),
        ..Report::default()
    };
    if args.check {
        out.line(format!(
            "{} ({} channel, from {})",
            resolved.source, resolved.channel, resolved.origin
        ));
        print_check(&out, current, &target);
        out.event(&report);
        return Ok(());
    }
    if crate::version::CHANNEL == "dev" && !args.force {
        bail!(
            "this is a local build (channel dev, {}): `rustbucket update --force` replaces it with \
             a published one",
            crate::version::BUILD_VERSION
        );
    }
    if args.to.is_none() {
        if current == Some(target.sequence) {
            out.line(format!("up to date: {}", crate::version::BUILD_VERSION));
            install::release_hold(&paths.data_dir);
            // The installed binary is current; the daemon may still run an
            // older one (an installer run, a cancelled swap).
            let binary = install::installed_binary()?;
            match daemon_state(&paths, &binary).await {
                Daemon::Other => {
                    let kind = SwapKind::Update {
                        install: binary.clone(),
                        sequence: current,
                    };
                    swap(&paths, &out, &mut report, binary, kind).await?;
                    final_line(&out, &report);
                }
                Daemon::Selfdev(provenance) => {
                    out.line(format!(
                        "the daemon runs a self-dev build ({provenance}): left as it is; \
                         `rustbucket serve restart` starts the installed one"
                    ));
                    out.event(&report);
                }
                Daemon::None | Daemon::Same => out.event(&report),
            }
            return Ok(());
        }
        if current.is_some_and(|current| current > target.sequence) {
            out.line(format!(
                "this build ({}) is newer than the channel's newest ({}): nothing to do; \
                 `--to {}` goes back",
                crate::version::BUILD_VERSION,
                target.version,
                target.sequence
            ));
            out.event(&report);
            return Ok(());
        }
        ensure!(
            !install::bad_sequences(&paths.data_dir).contains(&target.sequence),
            "sequence {} failed to start a daemon here before, so it is not installed again by \
             itself; `rustbucket update --to {}` installs it anyway",
            target.sequence,
            target.sequence
        );
    }
    let binary = install::installed_binary()?;
    install::check_writable(&binary)?;
    // A running daemon moves only onto a build of its own protocol: another
    // would be installed and left for a restart that loses the sessions.
    if target.protocol != rb_ipc::PROTOCOL_VERSION
        && !args.force
        && control::call(&paths.socket_path, Request::Inspect)
            .await
            .is_ok()
    {
        bail!(
            "sequence {} speaks protocol {}, this daemon {}: it cannot move with its sessions \
             kept. Stop the daemon (`rustbucket serve kill`) and update, or pass --force",
            target.sequence,
            target.protocol,
            rb_ipc::PROTOCOL_VERSION
        );
    }
    out.line(format!(
        "{} -> {}: downloading and verifying",
        current.map_or_else(
            || crate::version::BUILD_VERSION.to_string(),
            |s| s.to_string()
        ),
        target.sequence
    ));
    let staged = install::stage(
        &fetcher,
        &resolved,
        target,
        &paths.data_dir,
        crate::version::TARGET,
    )
    .await?;
    install::install(&staged.binary, &binary)?;
    report.installed = true;
    // A build the owner picked stays until a plain update; a plain update
    // lets automatic installs go on.
    match &args.to {
        Some(to) => install::hold(&paths.data_dir, &format!("--to {to}"))?,
        None => install::release_hold(&paths.data_dir),
    }
    // The record keeps where updates come from. Only `--adopt` sets that: a
    // `--channel` or an environment source is for this run. The record
    // learns the installed binary's path.
    match source::Record::read(&paths.data_dir)? {
        Some(mut record) => {
            record.install = Some(binary.clone());
            record.write(&paths.data_dir)?;
        }
        None if resolved.origin == source::Origin::Build && args.channel.is_none() => {
            source::Record {
                source: resolved.source.to_string(),
                channel: resolved.channel.clone(),
                install: Some(binary.clone()),
            }
            .write(&paths.data_dir)?;
        }
        None => {}
    }
    out.line(format!(
        "installed {} at {} (previous kept as {})",
        staged.manifest.version,
        binary.display(),
        install::prev_of(&binary).display()
    ));
    let kind = SwapKind::Update {
        install: binary.clone(),
        sequence: Some(staged.manifest.sequence),
    };
    swap(&paths, &out, &mut report, binary, kind).await?;
    final_line(&out, &report);
    Ok(())
}

/// `--verify-release`: the manifest at `path`, as the installer downloaded
/// it, signed by a key this binary trusts. Prints its artifact's sha256 for
/// this machine, which the installer compares with its download.
fn verify_release(
    paths: &DaemonPaths,
    path: &std::path::Path,
    channel: &str,
    allow_older: bool,
) -> Result<()> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut sig = path.as_os_str().to_owned();
    sig.push(".sig");
    let signature = std::fs::read_to_string(&sig)
        .with_context(|| format!("cannot read {}", std::path::Path::new(&sig).display()))?;
    let keys = release::trusted_keys(&source::extra_keys_of_process());
    let manifest = release::verified(&bytes, &signature, &keys, channel)?;
    if !allow_older {
        not_backwards(paths, &manifest)?;
    }
    println!("{}", manifest.artifact(crate::version::TARGET)?.sha256);
    Ok(())
}

/// The installer never takes a machine back: a release older than this
/// build, or one that failed to start a daemon here, is refused. A local
/// (`dev`) build has no sequence and takes any. `RUSTBUCKET_ALLOW_OLDER=1`
/// for the installer (`--allow-older`) overrides it.
fn not_backwards(paths: &DaemonPaths, manifest: &Manifest) -> Result<()> {
    if let Some(current) = crate::version::sequence() {
        ensure!(
            manifest.sequence >= current,
            "the channel offers sequence {}, older than this build ({current}): refusing to go \
             back. RUSTBUCKET_ALLOW_OLDER=1 installs it anyway",
            manifest.sequence
        );
    }
    ensure!(
        !install::bad_sequences(&paths.data_dir).contains(&manifest.sequence),
        "sequence {} failed to start a daemon here before: refusing it. RUSTBUCKET_ALLOW_OLDER=1 \
         installs it anyway",
        manifest.sequence
    );
    Ok(())
}

/// What runs as the daemon, against `binary`, by its sha256 (`Inspect`),
/// not by this CLI's own sequence.
enum Daemon {
    None,
    Same,
    Other,
    /// A build a self-dev session moved it onto: its provenance.
    Selfdev(String),
}

async fn daemon_state(paths: &DaemonPaths, binary: &std::path::Path) -> Daemon {
    let Ok(control::Response::Identity(identity)) =
        control::call(&paths.socket_path, control::Request::Inspect).await
    else {
        return Daemon::None;
    };
    if rb_daemon::handoff::binary_sha256(binary).is_ok_and(|sha| sha == identity.sha256) {
        return Daemon::Same;
    }
    // The last swap's plan says what moved the daemon onto what it runs.
    if let Ok(Some(plan)) =
        control::read_json::<control::SwapPlan>(&control::plan_path(&paths.data_dir))
        && plan.candidate.sha256 == identity.sha256
        && matches!(plan.kind, SwapKind::Selfdev)
    {
        return Daemon::Selfdev(plan.candidate.provenance);
    }
    Daemon::Other
}

/// The manifest of the build `to` names: a sequence, or a commit the
/// channel's newest manifest still lists.
async fn pinned(fetcher: &Fetcher, resolved: &source::Resolved, to: &str) -> Result<Manifest> {
    if let Ok(sequence) = to.parse::<u64>() {
        return fetcher.manifest(resolved, Some(sequence)).await;
    }
    let newest = fetcher.manifest(resolved, None).await?;
    if newest.commit.starts_with(to) || to.starts_with(&newest.commit) {
        return Ok(newest);
    }
    let found = newest
        .history
        .iter()
        .find(|published| published.commit.starts_with(to) || to.starts_with(&published.commit))
        .with_context(|| {
            format!(
                "the channel keeps no build of commit {to}; it keeps sequences {}",
                newest
                    .history
                    .iter()
                    .map(|published| published.sequence.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
    fetcher.manifest(resolved, Some(found.sequence)).await
}

fn print_check(out: &Out, current: Option<u64>, target: &Manifest) {
    let available = match current {
        Some(current) if current == target.sequence => {
            format!("up to date: {}", target.version)
        }
        Some(current) if current > target.sequence => format!(
            "this build ({}) is newer than the channel's newest ({})",
            crate::version::BUILD_VERSION,
            target.version
        ),
        _ => format!(
            "available: {} (this is {})",
            target.version,
            crate::version::BUILD_VERSION
        ),
    };
    out.line(available);
    for change in &target.changes {
        out.line(format!("  {change}"));
    }
}

/// The installer's step: this binary must be the one its signed manifest
/// describes; then the source is recorded for later updates.
async fn adopt(
    paths: &DaemonPaths,
    out: &Out,
    fetcher: &Fetcher,
    resolved: &source::Resolved,
    allow_older: bool,
) -> Result<()> {
    let manifest = fetcher.manifest(resolved, None).await?;
    if !allow_older {
        ensure!(
            !install::bad_sequences(&paths.data_dir).contains(&manifest.sequence),
            "sequence {} failed to start a daemon here before: refusing it. \
             RUSTBUCKET_ALLOW_OLDER=1 installs it anyway",
            manifest.sequence
        );
    }
    let artifact = manifest.artifact(crate::version::TARGET)?;
    let binary = install::installed_binary()?;
    let own = rb_daemon::handoff::binary_sha256(&binary)?;
    let expected = artifact
        .binary_sha256
        .as_deref()
        .context("the manifest gives no binary sha256 to check this binary against")?;
    ensure!(
        own == expected,
        "{} is not the binary sequence {} published (sha256 {own}, expected {expected}); run the \
         installer again",
        binary.display(),
        manifest.sequence
    );
    source::Record {
        source: resolved.source.to_string(),
        channel: resolved.channel.clone(),
        install: Some(binary.clone()),
    }
    .write(&paths.data_dir)?;
    out.line(format!(
        "rustbucket {} at {} updates from {} ({} channel)",
        manifest.version,
        binary.display(),
        resolved.source,
        resolved.channel
    ));
    out.event(&serde_json::json!({
        "adopted": manifest.version,
        "sequence": manifest.sequence,
        "binary": binary,
        "source": resolved.source.to_string(),
        "channel": resolved.channel,
    }));
    // An installer run that replaced the binary under a running daemon
    // moves it, as an update does. With none running, the next start must
    // run this binary, not one a finished swap left retained.
    let daemon = daemon_state(paths, &binary).await;
    if let Daemon::Selfdev(provenance) = &daemon {
        out.line(format!(
            "the daemon runs a self-dev build ({provenance}): left as it is; `rustbucket serve \
             restart` starts the installed one"
        ));
    }
    if matches!(daemon, Daemon::Other) {
        let mut report = Report {
            to_sequence: Some(manifest.sequence),
            version: Some(manifest.version.clone()),
            installed: true,
            daemon: "unchanged".into(),
            ..Report::default()
        };
        let kind = SwapKind::Update {
            install: binary.clone(),
            sequence: Some(manifest.sequence),
        };
        swap(paths, out, &mut report, binary, kind).await?;
        final_line(out, &report);
    } else if matches!(daemon, Daemon::None) {
        // No daemon: the next start must run this binary. A journal of an
        // unfinished swap is the recover's to settle, not the installer's.
        if let Err(error) = control::archive_terminal_journal(&paths.data_dir, "update") {
            out.line(format!("note: {error:#}"));
        }
    }
    Ok(())
}

/// `--rollback`: the previous binary back, and the daemon onto it.
async fn rollback(paths: &DaemonPaths, out: &Out) -> Result<()> {
    let binary = install::installed_binary()?;
    install::restore_previous(&binary)?;
    install::hold(&paths.data_dir, "rollback")?;
    out.line(format!(
        "restored the previous binary at {} (the one it replaced is now {})",
        binary.display(),
        install::prev_of(&binary).display()
    ));
    let mut report = Report {
        from_sequence: crate::version::sequence(),
        installed: true,
        daemon: "unchanged".into(),
        ..Report::default()
    };
    let kind = SwapKind::Rollback {
        install: binary.clone(),
    };
    swap(paths, out, &mut report, binary, kind).await?;
    final_line(out, &report);
    Ok(())
}

/// Move the running daemon onto `binary`. With no daemon running, the next
/// start runs it: the last swap's journal, which would make a launcher start
/// its retained binary instead, is moved aside.
async fn swap(
    paths: &DaemonPaths,
    out: &Out,
    report: &mut Report,
    binary: std::path::PathBuf,
    kind: SwapKind,
) -> Result<()> {
    let generation = std::sync::Arc::new(std::sync::Mutex::new(None::<u64>));
    let request = Request::Swap(SwapRequest {
        binary,
        kind: kind.clone(),
    });
    let seen = generation.clone();
    let json = out.json;
    let streaming = control::call_streaming(&paths.socket_path, request, move |event| {
        if let SwapEvent::Requested { generation, .. } = &event {
            *seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(*generation);
        }
        print_event(json, &event);
    });
    tokio::pin!(streaming);
    let response = loop {
        tokio::select! {
            response = &mut streaming => break response,
            _ = tokio::signal::ctrl_c() => {
                let Some(generation) = *generation.lock().unwrap_or_else(|e| e.into_inner()) else {
                    continue;
                };
                if !out.json {
                    eprintln!("stopping the wait; the daemon keeps running and moves at its next idle window");
                }
                if let Err(error) = control::call(&paths.socket_path, Request::Cancel { generation }).await {
                    eprintln!("the swap could not be cancelled: {error:#}");
                }
            }
        }
    };
    match response {
        Ok(_) => {}
        Err(error) if control::NoDaemon::in_chain(&error) => {
            control::archive_terminal_journal(&paths.data_dir, "update")?;
            report.daemon = "not_running".into();
            return Ok(());
        }
        Err(error)
            if control::Refusal::of(&error)
                .is_some_and(|refusal| refusal.blocker == control::Blocker::Cancelled) =>
        {
            let (daemon, note) = after_cancel(&paths.data_dir, &kind);
            report.daemon = daemon.into();
            if let Some(note) = note {
                out.line(note);
            }
            return Ok(());
        }
        Err(error) => {
            report.daemon = "unchanged".into();
            return Err(error.context("the daemon did not move; the update stays installed"));
        }
    }
    let generation = generation
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .context("the daemon named no swap")?;
    let outcome = wait_outcome(paths, generation).await?;
    if !outcome.committed {
        report.daemon = "rolled_back".into();
        let mut message = format!(
            "the new daemon did not start, so the previous one runs again: {}",
            outcome.reason
        );
        if matches!(kind, SwapKind::Update { .. }) {
            message
                .push_str(". The previous binary is back in place and this sequence is marked bad");
        }
        for line in &outcome.log_tail {
            message.push_str(&format!("\n  {line}"));
        }
        bail!(message);
    }
    report.daemon = "moved".into();
    report.sessions_kept = outcome.sessions_kept;
    report.tuis_reattached = reattached(paths, outcome.clients).await;
    Ok(())
}

/// What a cancelled swap leaves: the daemon moves at its next idle window
/// (`pending`) only onto the binary the installer record names, the one the
/// daemon takes from `update/pending.json`. For any other it stays as it is
/// (`unchanged`), and the note says how to move it.
fn after_cancel(data: &std::path::Path, kind: &SwapKind) -> (&'static str, Option<String>) {
    match kind {
        SwapKind::Update { install, .. } | SwapKind::Rollback { install }
            if !control::installer_names(data, install) =>
        {
            (
                "unchanged",
                Some(format!(
                    "the daemon keeps its binary: no installer record names {}, so it does not \
                     move by itself. Run `rustbucket update` again to move it",
                    install.display()
                )),
            )
        }
        _ => ("pending", None),
    }
}

fn print_event(json: bool, event: &SwapEvent) {
    if json {
        if let Ok(line) = serde_json::to_string(&serde_json::json!({ "event": event })) {
            println!("{line}");
        }
        return;
    }
    match event {
        SwapEvent::Requested { to_build, .. } => {
            eprintln!("moving the daemon to {to_build}");
        }
        SwapEvent::Waiting {
            wait, elapsed_ms, ..
        } => {
            eprintln!(
                "waiting {}s for {}",
                elapsed_ms / 1000,
                if wait.is_empty() {
                    "the last admitted work".to_string()
                } else {
                    wait.iter()
                        .map(describe_wait)
                        .collect::<Vec<_>>()
                        .join("; ")
                }
            );
        }
        SwapEvent::Switching { to_build, .. } => eprintln!("switching to {to_build}"),
        SwapEvent::Cancelled { reason, .. } => eprintln!("cancelled: {reason}"),
        SwapEvent::RolledBack { reason, .. } => eprintln!("rolled back: {reason}"),
        SwapEvent::Committed { .. } => {}
    }
}

fn describe_wait(item: &WaitItem) -> String {
    let kind = serde_json::to_value(item.kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default();
    match item.pid {
        Some(pid) => format!("{kind} {} (pid {pid})", item.title),
        None => format!("{kind} {}", item.title),
    }
}

/// The supervisor's outcome for `generation`, once it wrote it.
async fn wait_outcome(paths: &DaemonPaths, generation: u64) -> Result<SwapOutcome> {
    let deadline = tokio::time::Instant::now() + SWAP_WITHIN;
    loop {
        if let Some(outcome) =
            control::read_json::<SwapOutcome>(&control::outcome_path(&paths.data_dir))?
            && outcome.generation == generation
        {
            return Ok(outcome);
        }
        // A supervisor that died before it wrote one leaves the journal.
        if let Some(journal) = control::read_json::<rb_daemon::handoff::Journal>(
            &paths.data_dir.join("handoff/journal.json"),
        )? && journal.generation == generation
            && journal.phase == rb_daemon::handoff::Phase::Aborted
        {
            bail!(
                "the swap stopped before the old daemon exited, which keeps running: {}",
                journal.failure.unwrap_or_default()
            );
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "the swap did not finish within {}s; `rustbucket serve status` shows where it is",
            SWAP_WITHIN.as_secs()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// How many of the `expected` clients came back to the new daemon, waiting
/// a moment for them.
async fn reattached(paths: &DaemonPaths, expected: u32) -> u32 {
    let deadline = tokio::time::Instant::now() + REATTACH_WITHIN;
    let mut seen = 0;
    loop {
        if let Some(info) = rb_client::daemon::query_daemon_info(&paths.socket_path).await
            && let Some(clients) = info.attached_clients
        {
            seen = clients as u32;
        }
        if seen >= expected || tokio::time::Instant::now() >= deadline {
            return seen.min(expected.max(seen));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn final_line(out: &Out, report: &Report) {
    let from = report.from_sequence.map_or_else(
        || crate::version::BUILD_VERSION.to_string(),
        |s| s.to_string(),
    );
    let to = report
        .to_sequence
        .map_or_else(|| "the previous binary".to_string(), |s| s.to_string());
    let daemon = match report.daemon.as_str() {
        "moved" => format!(
            "daemon moved, {} session{} kept, {} TUI{} reattached",
            report.sessions_kept,
            if report.sessions_kept == 1 { "" } else { "s" },
            report.tuis_reattached,
            if report.tuis_reattached == 1 { "" } else { "s" }
        ),
        "not_running" => "no daemon running; the next start runs the new binary".into(),
        "pending" => "daemon moves at its next idle window".into(),
        other => format!("daemon {other}"),
    };
    out.line(format!("{from} -> {to}, {daemon}"));
    out.event(report);
}

#[cfg(test)]
mod tests;
