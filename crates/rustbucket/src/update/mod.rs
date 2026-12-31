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
                         `rustbucket server restart` starts the installed one"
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
    // The CLI and the running server can be different builds. Check the
    // latter before touching the installation, even for a release whose
    // protocol matches this CLI.
    if !args.force {
        check_server_protocol(&paths, target.protocol).await?;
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

async fn check_server_protocol(paths: &DaemonPaths, candidate: u32) -> Result<()> {
    match control::call(&paths.socket_path, Request::Status).await {
        Ok(control::Response::Status(status)) => {
            ensure!(
                status.supports_restart,
                "The running server predates the current handoff command. Finish work, close clients and run `rustbucket server kill` before updating. The installation was left unchanged."
            );
            ensure!(
                status.protocol == candidate,
                "The update uses protocol {candidate} and the running server uses {}. \
                 Finish active work, close clients and run `rustbucket server kill` before updating. \
                 The installation was left unchanged.",
                status.protocol
            );
        }
        Err(error) if control::NoDaemon::in_chain(&error) => {
            ensure!(
                !rb_client::daemon::read_pid(paths)
                    .await?
                    .is_some_and(rb_sys::process::is_live),
                "A server is running but its protocol could not be checked. \
                 Finish work and close clients before updating."
            );
        }
        Ok(_) => bail!("Unexpected response to the server compatibility check."),
        Err(error) => {
            return Err(error.context("Could not check server compatibility before updating"));
        }
    }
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
        && plan
            .requested_by
            .iter()
            .any(|who| matches!(who, rb_ipc::swap::SwapRequester::Session { .. }))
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
            "the daemon runs a self-dev build ({provenance}): left as it is; `rustbucket server \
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
    let generation = match request_swap(paths, binary, kind.clone(), out.json, false).await {
        Ok(generation) => generation,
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
            } else {
                out.line("The update remains pending until the server is idle.");
            }
            return Ok(());
        }
        Err(error) => {
            return Err(
                error.context("Could not finish the handoff. Check `rustbucket server status`.")
            );
        }
    };
    let outcome = wait_outcome(paths, generation).await?;
    if !outcome.committed {
        report.daemon = "rolled_back".into();
        let mut message = format!(
            "The new server did not start. Handoff rolled back. {} Check `rustbucket server status` before retrying.",
            outcome.reason
        );
        for line in &outcome.log_tail {
            message.push_str(&format!("\n  {line}"));
        }
        bail!(message);
    }
    report.daemon = "moved".into();
    report.sessions_kept = outcome.sessions_kept;
    report.tuis_reattached = reattached(paths, &outcome).await?;
    Ok(())
}

/// Use the same drain, checkpoint, attestation and rollback as an update.
pub(crate) async fn restart(paths: &DaemonPaths) -> Result<()> {
    let generation = request_swap(
        paths,
        crate::run::own_exe()?,
        SwapKind::Restart,
        false,
        true,
    )
    .await
    .context("Server restart did not complete")?;
    let outcome = wait_outcome(paths, generation).await?;
    ensure!(
        outcome.committed,
        "Server restart rolled back. {} Check `rustbucket server status` before retrying.",
        outcome.reason
    );
    let clients = reattached(paths, &outcome).await?;
    println!(
        "Server restarted · {} session{} kept · {clients}/{} interactive clients connected",
        outcome.sessions_kept,
        if outcome.sessions_kept == 1 { "" } else { "s" },
        outcome.clients
    );
    if clients < outcome.clients {
        eprintln!(
            "Some clients have not returned. Use /reconnect in those terminals or resume the saved sessions."
        );
    }
    Ok(())
}

async fn request_swap(
    paths: &DaemonPaths,
    binary: std::path::PathBuf,
    kind: SwapKind,
    json: bool,
    restart: bool,
) -> Result<u64> {
    let (requested, mut started) = tokio::sync::oneshot::channel();
    let mut requested = Some(requested);
    let request = Request::Swap(SwapRequest { binary, kind });
    let mut display = WaitDisplay::default();
    let streaming = control::call_streaming(&paths.socket_path, request, move |event| {
        if let SwapEvent::Requested { generation, .. } = &event
            && let Some(sender) = requested.take()
        {
            let _ = sender.send(*generation);
        }
        if !json {
            if let SwapEvent::Waiting {
                wait,
                elapsed_ms,
                refresh_secs,
                ..
            } = &event
            {
                display.draw(wait, *elapsed_ms, *refresh_secs);
                return;
            }
            display.clear();
        }
        print_event(json, &event);
    });
    tokio::pin!(streaming);
    // A candidate probe may take a while. Remember Ctrl-C during the
    // probe and cancel as soon as the daemon issues the generation.
    let mut cancel = false;
    loop {
        tokio::select! {
            response = &mut streaming => {
                response?;
                return started.try_recv().context("the daemon named no swap");
            }
            _ = tokio::signal::ctrl_c(), if !cancel => {
                cancel = true;
                if !json {
                    eprintln!("{}", if restart { "Cancelling restart…" } else { "Cancelling update handoff…" });
                }
            }
            generation = &mut started, if cancel => {
                let generation = generation.context("the daemon named no swap")?;
                if let Err(error) = control::call(&paths.socket_path, Request::Cancel { generation }).await {
                    eprintln!("the swap could not be cancelled: {error:#}");
                }
                streaming.await?;
                return Ok(generation);
            }
        }
    }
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
            eprintln!("Preparing server {to_build}");
        }
        SwapEvent::Waiting { .. } => {} // Handled by WaitDisplay.
        SwapEvent::Switching { .. } => eprintln!("Saving sessions and switching servers…"),
        SwapEvent::Cancelled { reason, .. } => eprintln!("cancelled: {reason}"),
        SwapEvent::RolledBack { reason, .. } => eprintln!("rolled back: {reason}"),
        SwapEvent::Committed { .. } => {}
    }
}

#[derive(Default)]
struct WaitDisplay {
    previous: Option<Vec<WaitItem>>,
    lines: usize,
}

impl WaitDisplay {
    fn clear(&mut self) {
        if self.lines > 0 {
            eprint!("\x1b[{}A\r\x1b[J", self.lines);
            self.lines = 0;
        }
    }

    fn draw(&mut self, wait: &[WaitItem], elapsed: u64, refresh: Option<u64>) {
        use std::io::IsTerminal;
        let interactive = std::io::stderr().is_terminal()
            && std::env::var_os("TERM").is_none_or(|term| term != "dumb");
        if !interactive && self.previous.as_deref() == Some(wait) {
            return;
        }
        let (width, height) = if interactive {
            terminal_bounds()
        } else {
            (usize::MAX, usize::MAX)
        };
        let rows = wait_table(self.previous.as_deref(), wait, elapsed, refresh, height);
        self.clear();
        for row in &rows {
            eprintln!("{}", fitted(row, width));
        }
        self.lines = if interactive { rows.len() } else { 0 };
        self.previous = Some(wait.to_vec());
    }
}

fn terminal_bounds() -> (usize, usize) {
    let mut size = std::mem::MaybeUninit::<libc::winsize>::uninit();
    // SAFETY: TIOCGWINSZ initializes one winsize on success. stderr is
    // borrowed for this call and no pointer escapes it.
    if unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, size.as_mut_ptr()) } == 0 {
        // SAFETY: the ioctl succeeded.
        let size = unsafe { size.assume_init() };
        if size.ws_col > 0 && size.ws_row > 0 {
            return (
                (size.ws_col as usize).saturating_sub(1),
                (size.ws_row as usize).saturating_sub(1),
            );
        }
    }
    (70, 20)
}

fn fitted(text: &str, width: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    let clean: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if clean.width() <= width {
        return clean;
    }
    if width == 0 {
        return String::new();
    }
    let mut remaining = width - 1;
    let mut output = String::new();
    for ch in clean.chars() {
        let Some(left) = remaining.checked_sub(ch.width().unwrap_or(0)) else {
            break;
        };
        remaining = left;
        output.push(ch);
    }
    output.push('…');
    output
}

fn same_work(a: &WaitItem, b: &WaitItem) -> bool {
    a.kind == b.kind
        && a.session == b.session
        && a.id == b.id
        && a.since == b.since
        && (a.id.is_some() || a.title == b.title)
}

fn wait_table(
    previous: Option<&[WaitItem]>,
    wait: &[WaitItem],
    elapsed: u64,
    refresh: Option<u64>,
    height: usize,
) -> Vec<String> {
    let gone = previous
        .unwrap_or_default()
        .iter()
        .filter(|old| !wait.iter().any(|row| same_work(old, row)))
        .count();
    let added = wait
        .iter()
        .filter(|row| previous.is_some_and(|last| !last.iter().any(|old| same_work(old, row))))
        .count();
    let mut rows = vec![format!(
        "Restart · {}s · {} waiting · {} new · {} cleared",
        elapsed / 1000,
        wait.len(),
        added,
        gone
    )];
    let next = refresh.map_or_else(
        || "Refresh on change or heartbeat".to_string(),
        |secs| format!("Refresh on change or every {secs}s"),
    );
    rows.push(format!("{next} · Ctrl-C cancels restart"));
    if wait.is_empty() {
        rows.push("Finishing admitted work".to_string());
    } else {
        rows.push("STATE    KIND      SESSION       WORK".into());
        let room = height.saturating_sub(3);
        let shown = if wait.len() > room {
            room.saturating_sub(1)
        } else {
            wait.len()
        };
        for row in wait.iter().take(shown) {
            let new = previous.is_some_and(|last| !last.iter().any(|old| same_work(old, row)));
            rows.push(describe_wait(row, if new { "new" } else { "waiting" }));
        }
        if shown < wait.len() {
            rows.push(format!("… {} more", wait.len() - shown));
        }
    }
    if wait
        .iter()
        .any(|item| item.kind == rb_ipc::swap::WaitKind::Job)
        && rows.len() < height
    {
        rows.push("Use /jobs to inspect or stop a background job.".into());
    }
    rows.truncate(height);
    rows
}

fn describe_wait(item: &WaitItem, state: &str) -> String {
    let kind = serde_json::to_value(item.kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default();
    let owner = if item.session.is_empty() {
        "daemon".into()
    } else {
        fitted(&item.session, 12)
    };
    let mut line = format!("{state:<8} {kind:<9} {owner:<13} ");
    if let Some(id) = &item.id {
        line.push_str(&format!("[{id}] "));
    }
    if let Some(pid) = item.pid {
        line.push_str(&format!("pid {pid} "));
    }
    line.push_str(&item.title);
    fitted(&line, usize::MAX)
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
            "the swap did not finish within {}s; `rustbucket server status` shows where it is",
            SWAP_WITHIN.as_secs()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// How many of the `expected` clients came back to the new daemon, waiting
/// a moment for them.
async fn reattached(paths: &DaemonPaths, outcome: &SwapOutcome) -> Result<u32> {
    let expected = outcome.clients;
    let mut connected = None;
    // The supervisor writes the outcome *before* commit. Even with no
    // clients, wait until the daemon accepts sessions before claiming success.
    let deadline = tokio::time::Instant::now() + REATTACH_WITHIN;
    loop {
        let ready = async {
            let control::Response::Status(status) =
                control::call(&paths.socket_path, Request::Status)
                    .await
                    .ok()?
            else {
                return None;
            };
            if status.dormant || status.fenced || status.generation != outcome.generation {
                return None;
            }
            match status.interactive_clients {
                Some(count) => Some(count),
                None => rb_client::daemon::query_daemon_info(&paths.socket_path)
                    .await?
                    .attached_clients
                    .map(|n| n.saturating_sub(1) as u32),
            }
        };
        let seen = tokio::time::timeout_at(deadline, ready)
            .await
            .ok()
            .flatten();
        if let Some(count) = seen {
            if count >= expected {
                return Ok(expected);
            }
            connected = Some(count);
        }
        if tokio::time::Instant::now() >= deadline {
            return connected
                .context("Could not confirm server readiness. Check `rustbucket server status`.");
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
