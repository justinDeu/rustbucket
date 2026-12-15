//! The processes a daemon swap runs, and the owner's restart.
use anyhow::{Context, Result, bail, ensure};
use rb_client::daemon::DaemonPaths;
use rb_daemon::control::{self, Request, Response};
use rb_daemon::handoff::{Journal, Phase, VerifiedCandidate, binary_sha256};
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

/// How long a candidate may take to describe itself. One that hangs in early
/// startup must not wedge the swap that asked.
const DESCRIBE_WITHIN: std::time::Duration = std::time::Duration::from_secs(30);

/// The processes of a swap, as this binary starts them: a candidate's
/// `server handoff describe`, and `server handoff run <plan>` from the image
/// the daemon runs, which speaks its control protocol.
pub struct NativeSwaps;

#[async_trait::async_trait]
impl rb_daemon::SwapProcesses for NativeSwaps {
    async fn describe(&self, binary: &std::path::Path) -> Result<VerifiedCandidate> {
        let child = tokio::process::Command::new(binary)
            .args(["server", "handoff", "describe"])
            .env_remove(crate::selfdev_mode::TOOL_MARKER)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("cannot run {}", binary.display()))?;
        let output = tokio::time::timeout(DESCRIBE_WITHIN, child.wait_with_output())
            .await
            .with_context(|| {
                format!(
                    "{} did not describe itself within {}s",
                    binary.display(),
                    DESCRIBE_WITHIN.as_secs()
                )
            })??;
        ensure!(
            output.status.success(),
            "{} could not describe itself: {}",
            binary.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let candidate: VerifiedCandidate =
            serde_json::from_slice(&output.stdout).with_context(|| {
                format!(
                    "{} did not describe itself as a candidate",
                    binary.display()
                )
            })?;
        let path = binary.to_path_buf();
        ensure!(
            tokio::task::spawn_blocking(move || binary_sha256(&path)).await?? == candidate.sha256,
            "{}'s description does not match its bytes",
            binary.display()
        );
        Ok(VerifiedCandidate {
            path: binary.to_path_buf(),
            ..candidate
        })
    }

    fn start_supervisor(&self, plan: &std::path::Path) -> Result<u32> {
        let log_path = plan.with_extension("log");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let mut command = Command::new(crate::run::running_image()?);
        command
            .args(["server", "handoff", "run"])
            .arg(plan)
            .env_remove(crate::selfdev_mode::TOOL_MARKER)
            .env_remove("RUSTBUCKET_HANDOFF_GENERATION")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // The supervisor outlives the old daemon: a session of its own, and
        // none of the daemon's descriptors (its tool-supervisor lease).
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let pid = child.id();
        // Reaped when it ends while this daemon still runs: an aborted swap
        // leaves no zombie.
        std::thread::spawn(move || child.wait());
        Ok(pid)
    }
}

pub(crate) fn write_diagnostics(
    f: &mut impl std::fmt::Write,
    diagnostics: &[String],
) -> std::fmt::Result {
    if diagnostics.is_empty() {
        return Ok(());
    }
    write!(f, "; config diagnostics: {}", diagnostics.join("; "))
}

/// The environment for a daemon that replaces or restores the one with
/// `pid`: that daemon's own environment, read from `/proc/<pid>/environ`
/// while it runs, so a switch run from a shell with other variables (an
/// unset API key, a test flag) never changes what the daemon sees. Without
/// it (the daemon is gone), this process's environment. Either way the
/// handoff's own variables and the tool marker are dropped, and so is a
/// `RUSTBUCKET_DATA_DIR` that only repeats the default: a relaunch that set
/// it passed it to every tool command, and a nested `HOME=$(mktemp -d) rustbucket`
/// then reached the live daemon. The values stay in memory.
pub(crate) fn daemon_environment(pid: Option<u32>) -> Vec<(OsString, OsString)> {
    let inherited = pid
        .and_then(|pid| std::fs::read(format!("/proc/{pid}/environ")).ok())
        .map(|bytes| parse_environ(&bytes))
        .unwrap_or_else(|| std::env::vars_os().collect());
    launch_environment(inherited)
}

fn parse_environ(bytes: &[u8]) -> Vec<(OsString, OsString)> {
    use std::os::unix::ffi::OsStrExt;
    bytes
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let at = entry.iter().position(|byte| *byte == b'=')?;
            (at > 0).then(|| {
                (
                    std::ffi::OsStr::from_bytes(&entry[..at]).to_owned(),
                    std::ffi::OsStr::from_bytes(&entry[at + 1..]).to_owned(),
                )
            })
        })
        .collect()
}

fn launch_environment(vars: Vec<(OsString, OsString)>) -> Vec<(OsString, OsString)> {
    let default_data = vars
        .iter()
        .find(|(name, _)| name == "HOME")
        .map(|(_, home)| std::path::Path::new(home).join(".local/state/rustbucket"));
    vars.into_iter()
        .filter(|(name, value)| {
            if name == "RUSTBUCKET_HANDOFF_GENERATION" || name == crate::selfdev_mode::TOOL_MARKER {
                return false;
            }
            name != "RUSTBUCKET_DATA_DIR"
                || default_data
                    .as_deref()
                    .is_none_or(|default| std::path::Path::new(value) != default)
        })
        .collect()
}

pub async fn restart_server(paths: DaemonPaths, force: bool) -> Result<()> {
    if force {
        eprintln!(
            "Forcing a cold restart. Running work may be interrupted and clients disconnected."
        );
        return queue_restart(paths, true);
    }
    eprintln!("Checking server compatibility…");
    match control::call(&paths.socket_path, Request::Status).await {
        Ok(Response::Status(status)) => {
            ensure!(
                !status.dormant && !status.draining && !status.fenced,
                "A handoff is already in progress. Check `rustbucket server status`."
            );
            ensure!(
                status.protocol == rb_ipc::PROTOCOL_VERSION,
                "Server protocol {} is incompatible with this build ({}). The running server was left alone. Finish work and close clients before `rustbucket server restart --force`, then resume with the updated client.",
                status.protocol,
                rb_ipc::PROTOCOL_VERSION
            );
            ensure!(
                status.supports_restart,
                "This server predates the current handoff command. Finish work and close clients before a one-time `rustbucket server restart --force`, then resume with the updated client."
            );
            crate::update::restart(&paths).await
        }
        Ok(_) => bail!("Unexpected server status. Check `rustbucket server status`."),
        Err(error) if control::NoDaemon::in_chain(&error) => queue_restart(paths, false),
        Err(error) => Err(error
            .context("Could not check server compatibility. Check `rustbucket server status`.")),
    }
}

/// A controlled restart is distinct from a reversible handoff: --force may
/// interrupt work. This bootstraps older daemons that cannot migrate their
/// in-memory approval state; saved calls are never treated as approved.
fn queue_restart(paths: DaemonPaths, force: bool) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let logs = paths.data_dir.join("logs");
    std::fs::create_dir_all(&logs)?;
    let operation = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    );
    let path = logs.join(format!("restart-{operation}.log"));
    let log = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    let mut command = Command::new(crate::run::own_exe()?);
    command.args(["server", "restart-worker"]);
    if force {
        command.arg("--force");
    }
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // Do not inherit an old daemon's tool-supervisor lease.
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // The worker runs in a session of its own, so a Ctrl-C here cannot stop
    // it halfway. This command still waits for it and reports what happened:
    // a restart that printed "queued" and then failed in a log nobody read
    // left the owner believing it was pending.
    let mut child = command.spawn()?;
    let status = child.wait()?;
    let log = std::fs::read_to_string(&path).unwrap_or_default();
    if status.success() {
        if let Some(line) = log
            .lines()
            .rev()
            .find(|line| line.starts_with("rustbucket: "))
        {
            println!("{line}");
        }
        return Ok(());
    }
    let reason = log
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("the restart worker printed nothing");
    bail!("restart failed: {reason}; log={}", path.display())
}

/// How long a stopped daemon gets to exit on SIGTERM.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

pub async fn restart(paths: DaemonPaths, force: bool) -> Result<()> {
    use rb_daemon::runtime_lease::RuntimeLease;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::time::Duration;
    // Keep reconnecting clients from auto-starting a retained older executable
    // between stopping the old process and publishing the requested build.
    let _launch = RuntimeLease::acquire(&paths.lock_path)?;
    eprintln!("restart: launch lease acquired");
    let journal_path = paths.data_dir.join("handoff/journal.json");
    let prior = match std::fs::read(&journal_path) {
        Ok(bytes) => {
            let journal: Journal = serde_json::from_slice(&bytes)?;
            ensure!(
                matches!(
                    journal.phase,
                    Phase::Committed | Phase::Aborted | Phase::RolledBack
                ),
                "activation is unfinished; recover it before restarting"
            );
            Some(journal)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let pid = rb_client::daemon::read_pid(&paths).await?;
    if let Some(pid) = pid.filter(|pid| rb_client::daemon::pid_exists(*pid)) {
        // A daemon appeared between the status probe and the launch
        // lease, or is too old to support the control endpoint.
        ensure!(
            force,
            "A server is running but could not be handed over. Check `rustbucket server status`. Finish work and close clients before using --force."
        );
        let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        ensure!(
            descriptor >= 0,
            "pin daemon pid={pid}: {}",
            std::io::Error::last_os_error()
        );
        let descriptor = unsafe { OwnedFd::from_raw_fd(descriptor as i32) };
        let signal = |signal: libc::c_int| -> Result<()> {
            ensure!(
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        descriptor.as_raw_fd(),
                        signal,
                        std::ptr::null::<libc::siginfo_t>(),
                        0,
                    )
                } == 0,
                "signal daemon pid={pid}: {}",
                std::io::Error::last_os_error()
            );
            Ok(())
        };
        eprintln!("restart: stopping pid={pid}");
        signal(libc::SIGTERM)?;
        // A SIGTERM'd daemon pauses its turns at a boundary, then saves.
        // Give it time for that before --force escalates to SIGKILL.
        let mut deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
        let mut escalated = false;
        loop {
            let mut poll = libc::pollfd {
                fd: descriptor.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut poll, 1, 0) } > 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                ensure!(force && !escalated, "daemon did not stop");
                eprintln!("restart: shutdown timed out; stopping pinned pid={pid}");
                signal(libc::SIGKILL)?;
                escalated = true;
                deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    eprintln!("restart: previous process exited");
    rb_client::daemon::cleanup_state(&paths).await?;
    if let Some(journal) = prior {
        let archive = journal_path.with_file_name(format!(
            "journal.before-restart-{}-{}.json",
            journal.generation,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        std::fs::rename(&journal_path, archive)?;
    }
    let stderr = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.stderr_path)?;
    let program = crate::run::own_exe()?;
    let mut command = Command::new(&program);
    command.arg("server");
    command
        .env_remove("RUSTBUCKET_HANDOFF_GENERATION")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    eprintln!("restart: starting requested executable");
    let mut child = command.spawn()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(Response::Identity(identity)) =
            control::call(&paths.socket_path, Request::Inspect).await
        {
            ensure!(
                identity.sha256 == binary_sha256(&program)?,
                "restarted daemon has the wrong executable"
            );
            println!("rustbucket: server ready (pid {})", identity.pid);
            break;
        }
        if let Some(status) = child.try_wait()? {
            bail!(
                "new daemon exited: {status}; see {}",
                paths.stderr_path.display()
            );
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "new daemon did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    #[test]
    fn environ_bytes_parse_into_pairs() {
        let parsed = parse_environ(b"A=1\0B=x=y\0\0=bad\0C=\0");
        assert_eq!(parsed, vars(&[("A", "1"), ("B", "x=y"), ("C", "")]));
    }

    // Regression: a switch run with ZAI_API_KEY unset started a daemon with
    // no provider, and the relaunch exported RUSTBUCKET_DATA_DIR to every tool.
    #[test]
    fn a_relaunch_keeps_the_daemons_variables_and_drops_the_handoffs() {
        let kept = launch_environment(vars(&[
            ("HOME", "/home/owner"),
            ("ZAI_API_KEY", "k"),
            ("RUSTBUCKET_DATA_DIR", "/home/owner/.local/state/rustbucket"),
            ("RUSTBUCKET_HANDOFF_GENERATION", "4"),
            (
                crate::selfdev_mode::TOOL_MARKER,
                "/home/owner/.local/state/rustbucket",
            ),
        ]));
        assert_eq!(kept, vars(&[("HOME", "/home/owner"), ("ZAI_API_KEY", "k")]));
    }

    #[test]
    fn a_data_dir_other_than_the_default_is_kept() {
        let kept = launch_environment(vars(&[
            ("HOME", "/home/owner"),
            ("RUSTBUCKET_DATA_DIR", "/tmp/rb-smoke"),
        ]));
        assert_eq!(
            kept,
            vars(&[
                ("HOME", "/home/owner"),
                ("RUSTBUCKET_DATA_DIR", "/tmp/rb-smoke")
            ])
        );
    }

    #[test]
    fn a_live_process_environment_is_read() {
        let own = daemon_environment(Some(std::process::id()));
        assert!(own.iter().any(|(name, _)| name == "PATH"));
    }
}
