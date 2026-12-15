//! The supervisor of a daemon swap, and the owner's recovery.
//!
//! The daemon starts `rustbucket server handoff run <plan>` once a swap's
//! drain is over: it checkpoints the old daemon, starts the new one dormant,
//! attests it, passes the ready gate (checkpoint loaded, socket bound, a
//! handshake answered) and commits, or rolls back to the retained old
//! binary. A rolled back update also puts the install directory's `.prev`
//! back and marks its sequence bad. No typed confirmation: the authority is
//! the owner's `rustbucket update` or a self-dev session's `selfdev_reload`,
//! which the daemon checked before it drained.
use anyhow::{Context, Result, bail, ensure};
use rb_client::daemon::DaemonPaths;
use rb_daemon::control::{self, Request, Response, SwapKind, SwapOutcome, SwapPlan};
use rb_daemon::handoff::*;
use rb_daemon::runtime_lease::RuntimeLease;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How long a candidate may take to come up and answer.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// How many lines of the new daemon's log a failed swap reports.
const LOG_TAIL: usize = 20;

pub async fn run(paths: DaemonPaths, action: crate::cli::HandoffAction) -> Result<()> {
    use crate::cli::HandoffAction;
    match action {
        HandoffAction::Describe => {
            let path = std::env::current_exe()?;
            let candidate = VerifiedCandidate {
                sha256: binary_sha256(&path)?,
                path,
                protocol: rb_ipc::PROTOCOL_VERSION,
                provenance: format!("native build {}", crate::version::BUILD_VERSION),
                reversible_checkpoint_format: control::FORMAT.into(),
                build: crate::version::BUILD_VERSION.into(),
            };
            println!("{}", serde_json::to_string(&candidate)?);
            Ok(())
        }
        HandoffAction::Recover => {
            crate::selfdev_mode::refuse_inside_tool(&paths.data_dir, "server handoff recover")?;
            tokio::task::spawn_blocking(move || recover(paths)).await?
        }
        HandoffAction::Run { plan } => {
            tokio::task::spawn_blocking(move || supervise(paths, &plan)).await?
        }
    }
}

/// Finish a swap a supervisor left unfinished: commit a candidate that is up
/// and attested, or restore the old daemon. It never starts a candidate
/// again, so it needs no authority beyond the owner's terminal.
fn recover(paths: DaemonPaths) -> Result<()> {
    let root = paths.data_dir.join("handoff");
    let plan = control::read_json::<SwapPlan>(&control::plan_path(&paths.data_dir))?;
    let mut host = Host::new(paths, plan)?;
    let _launch = RuntimeLease::acquire(&host.paths.lock_path)?;
    let mut supervisor = Supervisor::open(&root)?;
    let result = supervisor.recover(&mut host).map(|_| ());
    if let Err(error) = prune(&root, &host) {
        eprintln!("pruning retained handoff files failed: {error:#}");
    }
    result?;
    println!("swap recovery complete");
    Ok(())
}

/// Carry out the swap the daemon planned at `plan`.
fn supervise(paths: DaemonPaths, plan: &std::path::Path) -> Result<()> {
    let root = paths.data_dir.join("handoff");
    let plan: SwapPlan = control::read_json(plan)?.context("no swap plan")?;
    let generation = plan.generation;
    let mut host = Host::new(paths, Some(plan.clone()))?;
    let identity = host.inspect()?;
    // Captured while the old daemon runs: its replacement and its rollback
    // get its environment, never this process's.
    host.daemon_env = Some(crate::development::daemon_environment(Some(identity.pid)));
    let _launch = RuntimeLease::acquire(&host.paths.lock_path)?;
    let mut supervisor = Supervisor::open(&root)?;
    supervisor.recover(&mut host)?;
    let next = supervisor
        .journal()?
        .map_or(Some(1), |j| j.generation.checked_add(1))
        .context("generation exhausted")?;
    ensure!(
        next == generation,
        "the swap plan is for generation {generation}, the journal's next is {next}"
    );
    let old = VerifiedCandidate {
        path: std::path::PathBuf::from(format!("/proc/{}/exe", identity.pid)),
        sha256: identity.sha256,
        protocol: identity.protocol,
        provenance: "running executable attested over owner control".into(),
        reversible_checkpoint_format: control::FORMAT.into(),
        build: identity.build,
    };
    let sha256 = plan.candidate.sha256.clone();
    let authority = match plan.kind {
        SwapKind::Selfdev => ActivationAuthority::SelfDevelopment { sha256, generation },
        SwapKind::Restart | SwapKind::Update { .. } | SwapKind::Rollback { .. } => {
            ActivationAuthority::OwnerCommand { sha256, generation }
        }
    };
    let result = supervisor.activate(old, plan.candidate.clone(), authority, &mut host);
    if let Err(error) = prune(&root, &host) {
        eprintln!("pruning retained handoff files failed: {error:#}");
    }
    let journal = result?;
    let mut line = format!(
        "activated generation={} sha256={}",
        journal.generation, journal.candidate.sha256
    );
    crate::development::write_diagnostics(&mut line, &journal.diagnostics)?;
    println!("{line}");
    Ok(())
}

/// Delete what earlier swaps left in `root`, once its journal is terminal.
/// Retained binaries go unless the journal names them (the active
/// generation and the previous one) or the daemon runs from one (after an
/// abort, a copy of an older generation). Each attempt copied both binaries,
/// about 300 MB each for a debug build, and nothing deleted them.
fn prune(root: &std::path::Path, host: &Host) -> Result<()> {
    let Some(journal) = control::read_json::<Journal>(&root.join("journal.json"))? else {
        return Ok(());
    };
    if !matches!(
        journal.phase,
        Phase::Committed | Phase::RolledBack | Phase::Aborted
    ) {
        return Ok(());
    }
    let running = host
        .inspect()
        .ok()
        .and_then(|identity| std::fs::read_link(format!("/proc/{}/exe", identity.pid)).ok());
    prune_files(
        root,
        &[journal.old.path.as_path(), journal.candidate.path.as_path()],
        running.as_deref(),
    )
}

/// `<generation>-old-<n>` or `<generation>-candidate-<n>`.
fn retained_name(name: &str) -> bool {
    let mut parts = name.splitn(3, '-');
    let number = |part: Option<&str>| {
        part.is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    };
    number(parts.next())
        && matches!(parts.next(), Some("old" | "candidate"))
        && number(parts.next())
}

fn prune_files(
    root: &std::path::Path,
    journaled: &[&std::path::Path],
    running: Option<&std::path::Path>,
) -> Result<()> {
    // Without knowing what the daemon runs, a retained copy may be its
    // executable, which its tool launcher still names: keep them all.
    let running = running.map(|path| {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        let live = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(live))
    });
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if retained_name(name) {
            let keep = running.is_none()
                || running.as_deref() == Some(path.as_path())
                || journaled.contains(&path.as_path());
            if !keep {
                std::fs::remove_file(&path)?;
            }
        }
    }
    Ok(())
}

/// The last lines of `log`, the new daemon's stderr.
fn log_tail(log: &std::path::Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(log) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(LOG_TAIL)..]
        .iter()
        .map(|line| line.to_string())
        .collect()
}

/// A swap onto an update or a rollback failed: the install directory gets
/// the binary it had back, so it runs what the daemon runs, and a failed
/// update's sequence is never applied automatically again. Only while the
/// install directory still holds the candidate (`sha256`): a second run (a
/// recover after a failed commit request) must not swap it back in.
fn undo_install(data: &std::path::Path, kind: &SwapKind, sha256: &str) -> Result<()> {
    let (install, sequence) = match kind {
        SwapKind::Update { install, sequence } => (install, *sequence),
        SwapKind::Rollback { install } => (install, None),
        SwapKind::Selfdev | SwapKind::Restart => return Ok(()),
    };
    let holds_candidate =
        rb_daemon::handoff::binary_sha256(install).is_ok_and(|installed| installed == sha256);
    if holds_candidate && crate::update::install::prev_of(install).is_file() {
        crate::update::install::restore_previous(install)?;
    }
    if let Some(sequence) = sequence {
        crate::update::install::mark_bad(data, sequence)?;
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LaunchRecord {
    generation: u64,
    pid: u32,
    start: String,
}

fn process_start(pid: u32) -> Result<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    // comm can contain spaces and parentheses; field 22 follows the last ')'.
    let start = stat
        .rsplit_once(')')
        .context("invalid process stat")?
        .1
        .split_whitespace()
        .nth(19)
        .context("missing process start")?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    Ok(format!("{}:{start}", boot.trim()))
}

impl LaunchRecord {
    fn save(&self, root: &std::path::Path) -> Result<()> {
        let temporary = root.join("launch.tmp");
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        std::fs::rename(temporary, root.join("launch.json"))?;
        std::fs::File::open(root)?.sync_all()?;
        Ok(())
    }
}

fn stop_launch(root: &std::path::Path, generation: u64) -> Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let bytes = match std::fs::read(root.join("launch.json")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let record: LaunchRecord = serde_json::from_slice(&bytes)?;
    ensure!(
        record.generation <= generation,
        "launch generation mismatch"
    );
    if record.generation < generation {
        return Ok(());
    }
    // Acquire the kernel identity BEFORE checking starttime. A reused PID can
    // never be signalled between the comparison and the kill.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, record.pid, 0) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(error.into());
    }
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) };
    if process_start(record.pid).ok().as_ref() != Some(&record.start) {
        return Ok(());
    }
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error.into());
        }
    }
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    ensure!(
        unsafe { libc::poll(&mut poll, 1, 10_000) } > 0,
        "candidate did not exit"
    );
    Ok(())
}

struct Host {
    runtime: tokio::runtime::Runtime,
    paths: DaemonPaths,
    plan: Option<SwapPlan>,
    /// The build of the binary this supervisor started last: the candidate,
    /// or for a rollback the old one. Its handshake must say it.
    started: Option<String>,
    children: Vec<Child>,
    /// The environment every daemon this supervisor starts gets. Memory
    /// only: it holds the owner's keys.
    daemon_env: Option<Vec<(std::ffi::OsString, std::ffi::OsString)>>,
}

impl Host {
    fn new(paths: DaemonPaths, plan: Option<SwapPlan>) -> Result<Self> {
        Ok(Self {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            paths,
            plan,
            started: None,
            children: Vec::new(),
            daemon_env: None,
        })
    }
    fn call(&self, request: Request) -> Result<Response> {
        self.runtime
            .block_on(control::call(&self.paths.socket_path, request))
    }
    fn call_with_timeout(&self, request: Request, timeout: Duration) -> Result<Response> {
        self.runtime.block_on(async {
            tokio::time::timeout(timeout, control::call(&self.paths.socket_path, request))
                .await
                .context("supervisor control request timed out")?
        })
    }
    fn inspect(&self) -> Result<control::Identity> {
        match self.call_with_timeout(Request::Inspect, Duration::from_secs(10))? {
            Response::Identity(identity) => Ok(identity),
            _ => bail!("invalid identity response"),
        }
    }
    fn ok(&self, request: Request) -> Result<()> {
        ensure!(
            matches!(self.call(request)?, Response::Ok),
            "invalid control acknowledgement"
        );
        Ok(())
    }
    /// No daemon holds the runtime lease. The supervisor holds the launch
    /// lease, so none can start meanwhile.
    fn daemon_gone(&self) -> bool {
        RuntimeLease::acquire(&self.paths.socket_path.with_extension("runtime-lock")).is_ok()
    }
    fn wait_exit(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            for child in &mut self.children {
                let _ = child.try_wait();
            }
            if RuntimeLease::acquire(&self.paths.socket_path.with_extension("runtime-lock")).is_ok()
            {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "daemon runtime lease did not release"
            );
            #[expect(
                clippy::disallowed_methods,
                reason = "the CLI polls another process: its runtime lease is only observable by asking, there is no signal to wait on"
            )]
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The ready gate's handshake: the session socket takes a connection,
    /// and the dormant daemon answers a hello as it would a client's, in
    /// this protocol and as the candidate's build.
    fn handshake(&self, generation: u64) -> Result<()> {
        self.runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::UnixStream::connect(&self.paths.socket_path),
            )
            .await
            .context("the new daemon's socket did not take a connection in time")?
            .context("the new daemon's socket is not bound")?;
            Ok::<(), anyhow::Error>(())
        })?;
        let hello = rb_ipc::encode_line(&rb_ipc::ClientMessage::Hello(rb_ipc::Hello {
            protocol: rb_ipc::PROTOCOL_VERSION,
            client: "swap supervisor".into(),
            client_kind: rb_ipc::ClientKind::Headless,
            instance: None,
        }))?;
        let Response::Welcome(line) = self.call_with_timeout(
            Request::Handshake { generation, hello },
            Duration::from_secs(10),
        )?
        else {
            bail!("the new daemon did not answer the handshake");
        };
        let Ok(rb_ipc::ServerMessage::Welcome(welcome)) =
            rb_ipc::decode_line::<rb_ipc::ServerMessage>(&line)
        else {
            bail!(
                "the new daemon's handshake is not a welcome: {}",
                line.trim()
            );
        };
        ensure!(
            welcome.protocol == rb_ipc::PROTOCOL_VERSION,
            "the new daemon speaks protocol {}, not {}",
            welcome.protocol,
            rb_ipc::PROTOCOL_VERSION
        );
        let expected = self
            .started
            .clone()
            .or_else(|| self.plan.as_ref().map(|plan| plan.candidate.build.clone()))
            .filter(|build| !build.is_empty());
        if let Some(expected) = expected {
            ensure!(
                welcome.version == expected,
                "the new daemon says it is {}, not {expected}",
                welcome.version
            );
        }
        Ok(())
    }

    /// Before the commit request: the outcome for the daemon that runs next
    /// and for `rustbucket update`, and for a rolled back update, the
    /// install directory as it was.
    fn record_outcome(&self, generation: u64) -> Result<()> {
        let data = &self.paths.data_dir;
        let Some(journal) = control::read_json::<Journal>(&data.join("handoff/journal.json"))?
        else {
            return Ok(());
        };
        if journal.generation != generation {
            return Ok(());
        }
        let committed = journal.phase == Phase::Committed;
        let plan = self
            .plan
            .as_ref()
            .filter(|plan| plan.generation == generation);
        // The outcome is written even when the undo fails: `rustbucket
        // update` waits for it.
        let mut reason = journal.failure.clone().unwrap_or_default();
        if !committed
            && let Some(plan) = plan
            && let Err(error) = undo_install(data, &plan.kind, &plan.candidate.sha256)
        {
            tracing::error!(error = %format!("{error:#}"), "the install directory was not restored");
            reason = format!("{reason}; the previous binary was not put back: {error:#}");
        }
        let sessions = control::read_json::<Vec<String>>(&data.join("handoff/live-sessions.json"))
            .ok()
            .flatten()
            .map_or(0, |live| live.len() as u32);
        control::write_json(
            &control::outcome_path(data),
            &SwapOutcome {
                generation,
                committed,
                phase: rb_ipc::swap::SwapPhase::Start,
                reason,
                log_tail: if committed {
                    Vec::new()
                } else {
                    log_tail(&self.paths.stderr_path)
                },
                sessions_kept: sessions,
                clients: plan.map_or(0, |plan| plan.clients),
            },
        )
    }
}

impl ActivationHost for Host {
    fn drain(&mut self, generation: u64) -> Result<()> {
        self.ok(Request::Drain { generation })
    }
    fn checkpoint(&mut self, generation: u64) -> Result<Checkpoint> {
        match self.call(Request::Checkpoint { generation })? {
            Response::Checkpoint(checkpoint) => Ok(checkpoint),
            _ => bail!("invalid checkpoint response"),
        }
    }
    fn abort_drain(&mut self, generation: u64) -> Result<()> {
        match self.ok(Request::Reopen { generation }) {
            Ok(()) => Ok(()),
            // Recovering a swap whose old daemon died before it exited:
            // there is nothing to reopen, and the old binary is the one to
            // start, so the transaction can end as aborted.
            Err(error) if self.daemon_gone() => {
                eprintln!("no daemon to reopen ({error:#}); the previous binary stays active");
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
    fn exit_old(&mut self, generation: u64) -> Result<()> {
        if let Ok(identity) = self.inspect() {
            if identity.generation == generation {
                return Ok(());
            }
            ensure!(
                identity.generation < generation,
                "refusing to exit newer daemon"
            );
            let to_build = self
                .plan
                .as_ref()
                .map(|plan| plan.candidate.build.clone())
                .filter(|build| !build.is_empty());
            self.ok(Request::Exit {
                generation,
                to_build,
            })?;
        }
        self.wait_exit()
    }
    fn start(&mut self, generation: u64, binary: &VerifiedCandidate, _: &Checkpoint) -> Result<()> {
        self.started = Some(binary.build.clone());
        // The shell cannot execute the candidate until its identity is durable.
        // EOF (including supervisor death before release) exits without exec.
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("read -r gate && [ \"$gate\" = launch ] || exit 1; exec \"$@\"")
            .arg("handoff-launch")
            .arg(&binary.path)
            .arg("server")
            .env_clear()
            .envs(
                self.daemon_env
                    .clone()
                    .unwrap_or_else(|| crate::development::daemon_environment(None)),
            )
            .env("RUSTBUCKET_HANDOFF_GENERATION", generation.to_string())
            .current_dir(&self.paths.data_dir)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.paths.stderr_path)?,
            )
            .spawn()?;
        let record = LaunchRecord {
            generation,
            pid: child.id(),
            start: process_start(child.id())?,
        };
        record.save(&self.paths.data_dir.join("handoff"))?;
        child
            .stdin
            .take()
            .context("launch gate missing")?
            .write_all(b"launch\n")?;
        self.children.push(child);
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let mut last_error = "control endpoint not ready".to_string();
        loop {
            if let Some(status) = self.children.last_mut().unwrap().try_wait()? {
                bail!(
                    "candidate exited: {status}; startup diagnostics: {}",
                    self.paths.stderr_path.display()
                );
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let child = self.children.last_mut().expect("candidate child");
                let _ = child.kill();
                let _ = child.wait();
                bail!(
                    "candidate readiness timed out after {}s: {last_error}; startup diagnostics: {}",
                    STARTUP_TIMEOUT.as_secs(),
                    self.paths.stderr_path.display()
                );
            }
            match self.call_with_timeout(
                Request::Ready { generation },
                remaining.min(Duration::from_secs(2)),
            ) {
                Ok(Response::Ready(_)) => return Ok(()),
                Ok(response) => last_error = format!("unexpected readiness response: {response:?}"),
                Err(error) => last_error = format!("{error:#}"),
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "the CLI polls another process: its readiness is only observable by asking, there is no signal to wait on"
            )]
            std::thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(30)),
            );
        }
    }
    fn ready(&mut self, generation: u64) -> Result<Ready> {
        let ready =
            match self.call_with_timeout(Request::Ready { generation }, Duration::from_secs(2))? {
                Response::Ready(ready) => ready,
                _ => bail!("invalid readiness response"),
            };
        // The gate: the checkpoint is loaded (the attestation above), the
        // socket is bound and the daemon answers a client's hello.
        self.handshake(generation)?;
        Ok(ready)
    }
    fn stop_generation(&mut self, generation: u64) -> Result<()> {
        stop_launch(&self.paths.data_dir.join("handoff"), generation)?;
        if let Ok(identity) = self.inspect() {
            if identity.generation != generation {
                return Ok(());
            }
            self.ok(Request::Exit {
                generation,
                to_build: None,
            })?;
        }
        self.wait_exit()
    }
    fn commit(&mut self, generation: u64) -> Result<()> {
        if let Err(error) = self.record_outcome(generation) {
            eprintln!("the swap's outcome was not recorded: {error:#}");
        }
        self.ok(Request::Commit { generation })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_names_are_generation_role_attempt() {
        assert!(retained_name("12-old-0"));
        assert!(retained_name("3-candidate-11"));
        assert!(!retained_name("journal.json"));
        assert!(!retained_name("12-old-"));
        assert!(!retained_name("x-old-0"));
        assert!(!retained_name("12-new-0"));
        assert!(!retained_name("plan.json"));
    }

    // Regression: every attempt, aborted ones included, left two copies of
    // the binary in handoff/ and nothing deleted them.
    #[test]
    fn pruning_keeps_the_journaled_and_running_binaries() {
        let dir = rb_testing::TestDir::new();
        let root = dir.path();
        for name in [
            "1-old-0",
            "1-candidate-0",
            "2-old-0",
            "2-candidate-0",
            "3-old-0",
            "3-candidate-0",
            "journal.json",
            "launch.json",
        ] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let mut running = root.join("2-candidate-0").into_os_string();
        running.push(" (deleted)");
        prune_files(
            root,
            &[&root.join("3-old-0"), &root.join("3-candidate-0")],
            Some(std::path::Path::new(&running)),
        )
        .unwrap();
        let mut left: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "2-candidate-0",
                "3-candidate-0",
                "3-old-0",
                "journal.json",
                "launch.json",
            ]
        );
    }

    #[test]
    fn pruning_keeps_every_binary_when_the_running_one_is_unknown() {
        let dir = rb_testing::TestDir::new();
        std::fs::write(dir.path().join("1-old-0"), "").unwrap();
        prune_files(dir.path(), &[], None).unwrap();
        assert!(dir.path().join("1-old-0").exists());
    }

    #[test]
    fn a_failed_update_puts_the_previous_binary_back_and_marks_its_sequence_bad() {
        let dir = rb_testing::TestDir::new();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let install = bin.join("rustbucket");
        std::fs::write(&install, b"new").unwrap();
        std::fs::write(crate::update::install::prev_of(&install), b"old").unwrap();
        let kind = SwapKind::Update {
            install: install.clone(),
            sequence: Some(1412),
        };
        let candidate = rb_daemon::handoff::binary_sha256(&install).unwrap();
        undo_install(&dir, &kind, &candidate).unwrap();
        assert_eq!(std::fs::read(&install).unwrap(), b"old");
        assert_eq!(crate::update::install::bad_sequences(&dir), [1412]);
        // A second run (a recover) does not swap the failed build back in.
        undo_install(&dir, &kind, &candidate).unwrap();
        assert_eq!(std::fs::read(&install).unwrap(), b"old");
        // A self-dev swap leaves the install directory alone.
        undo_install(&dir, &SwapKind::Selfdev, &candidate).unwrap();
        assert_eq!(std::fs::read(&install).unwrap(), b"old");
    }
}
