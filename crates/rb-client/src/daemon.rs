//! Find a daemon, start one when none answers, and read its state files.
//! The program to start and every path arrive as values.

use anyhow::{Result, anyhow};
use rb_ipc::{ClientRequest, ServerEvent, decode_line, encode_line};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{Duration, Instant, sleep};

/// Where a daemon keeps its runtime files. The caller resolves every path,
/// so this module names no file of its own.
#[derive(Clone, Debug)]
pub struct DaemonPaths {
    pub data_dir: PathBuf,
    pub socket_path: PathBuf,
    pub pid_path: PathBuf,
    /// Held while one client launches the daemon.
    pub lock_path: PathBuf,
    /// The daemon's log, quoted when a start fails and stderr is empty.
    pub log_path: PathBuf,
    /// Where a starting daemon's stderr goes, quoted when the start fails.
    pub stderr_path: PathBuf,
}

/// The program that starts a daemon, with its arguments, environment and
/// working directory. The caller names it: a library that links this module
/// must not start its own executable by accident.
#[derive(Clone, Debug)]
pub struct DaemonLauncher {
    pub program: DaemonProgram,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// `None` runs the daemon in the data dir.
    pub cwd: Option<PathBuf>,
}

/// What a launcher runs.
#[derive(Clone)]
pub enum DaemonProgram {
    Path(PathBuf),
    /// Looked up at each launch, only when a launch is needed. A client's
    /// own binary can be replaced or deleted while it runs, so a path read
    /// at startup can be gone by the time a reconnect relaunches the daemon.
    Resolve(Arc<dyn Fn() -> Result<PathBuf> + Send + Sync>),
}

impl DaemonProgram {
    fn resolve(&self) -> Result<PathBuf> {
        match self {
            Self::Path(path) => Ok(path.clone()),
            Self::Resolve(resolve) => resolve(),
        }
    }
}

impl std::fmt::Debug for DaemonProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Path(path) => f.debug_tuple("Path").field(path).finish(),
            Self::Resolve(_) => f.write_str("Resolve(..)"),
        }
    }
}

impl DaemonLauncher {
    pub fn new(
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self::with_program(DaemonProgram::Path(program.into()), args)
    }

    /// A launcher whose program `resolve` names at each launch.
    pub fn resolving(
        resolve: impl Fn() -> Result<PathBuf> + Send + Sync + 'static,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self::with_program(DaemonProgram::Resolve(Arc::new(resolve)), args)
    }

    fn with_program(
        program: DaemonProgram,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            program,
            args: args.into_iter().map(Into::into).collect(),
            env: Vec::new(),
            cwd: None,
        }
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }
}

/// Bring the daemon up unless one answers on the socket.
///
/// Every client that finds the daemon gone calls this at once, so the launch
/// is serialized on a lock file in the data dir. The first caller spawns the
/// daemon and waits for the socket. The others queue on the lock, then find
/// the socket answering. Without it each caller spawned a daemon of its own
/// and the extras were orphaned.
pub async fn ensure_daemon_running(paths: &DaemonPaths, launcher: &DaemonLauncher) -> Result<()> {
    ensure_running_with(paths, |paths, stderr| spawn_daemon(paths, launcher, stderr)).await
}

/// Resolve only terminal activation journals. Fail closed on malformed state.
fn active_program(data: &Path) -> Result<Option<PathBuf>> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    #[derive(serde::Deserialize)]
    struct Artifact {
        path: PathBuf,
        sha256: String,
    }
    #[derive(serde::Deserialize)]
    struct Journal {
        version: u32,
        phase: String,
        old: Artifact,
        candidate: Artifact,
    }
    let bytes = match std::fs::read(data.join("handoff/journal.json")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let j: Journal = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(j.version == 1, "unsupported activation journal");
    let active = match j.phase.as_str() {
        "committed" => j.candidate,
        "rolled_back" | "aborted" => j.old,
        _ => {
            anyhow::bail!(
                "daemon activation interrupted; owner must run rustbucket server handoff recover"
            )
        }
    };
    let mut file = std::fs::File::open(&active.path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    anyhow::ensure!(
        format!("{:x}", hash.finalize()) == active.sha256,
        "active daemon artifact changed"
    );
    Ok(Some(active.path))
}

fn spawn_daemon(
    paths: &DaemonPaths,
    launcher: &DaemonLauncher,
    stderr: std::fs::File,
) -> Result<Option<Child>> {
    // A tokio command, so the child is reaped when it dies under this client.
    let program = match active_program(&paths.data_dir)? {
        Some(program) => program,
        None => launcher.program.resolve()?,
    };
    let child = Command::new(program)
        .args(&launcher.args)
        .envs(launcher.env.iter().map(|(k, v)| (k, v)))
        .env_remove("RUSTBUCKET_HANDOFF_GENERATION")
        .current_dir(launcher.cwd.as_ref().unwrap_or(&paths.data_dir))
        // The daemon serves every client, so it must not share the starter's
        // process group. A terminal's Ctrl-C, GNU `timeout` and a CI job's
        // kill signal the whole group, and the daemon shuts down on SIGINT
        // and SIGTERM.
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()?;
    Ok(Some(child))
}

/// How long a daemon has to open its socket, and how often the socket is
/// tried meanwhile. A try that fails is one refused `connect`, so trying
/// often costs nothing, and the client goes on the moment the daemon answers.
const SOCKET_WAIT: Duration = Duration::from_secs(4);
const SOCKET_POLL: Duration = Duration::from_millis(5);

async fn ensure_running_with(
    paths: &DaemonPaths,
    spawn: impl Fn(&DaemonPaths, std::fs::File) -> Result<Option<Child>>,
) -> Result<()> {
    if probe_socket(&paths.socket_path).await {
        return Ok(());
    }

    tokio::fs::create_dir_all(&paths.data_dir).await?;
    let _launch = LaunchLock::acquire(&paths.lock_path).await?;

    // Whoever held the lock before may have brought the daemon up.
    if probe_socket(&paths.socket_path).await {
        return Ok(());
    }

    // A crashed supervisor leaves a nonterminal journal. Never start the
    // client's stale executable into that transaction, even after its lock dies.
    active_program(&paths.data_dir)?;
    if let Some(pid) = read_pid(paths).await? {
        if pid_exists(pid) {
            let deadline = Instant::now() + SOCKET_WAIT;
            while Instant::now() < deadline {
                if probe_socket(&paths.socket_path).await {
                    return Ok(());
                }
                sleep(SOCKET_POLL).await;
            }

            return Err(anyhow!(
                "daemon process {pid} is running but socket is unavailable"
            ));
        }

        cleanup_state(paths).await?;
    }

    if let Some(dir) = paths.stderr_path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let stderr_path = &paths.stderr_path;
    let log_path = &paths.log_path;
    // The log is shared and appended to, so remember where it ended to
    // quote only what this start wrote.
    let log_offset = tokio::fs::metadata(log_path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let stderr_file = std::fs::File::create(stderr_path)?;

    let mut child = spawn(paths, stderr_file)?;

    let deadline = Instant::now() + SOCKET_WAIT;
    while Instant::now() < deadline {
        if probe_socket(&paths.socket_path).await {
            return Ok(());
        }
        // A daemon that already exited will never open the socket.
        if let Some(Ok(Some(status))) = child.as_mut().map(|c| c.try_wait()) {
            return Err(start_failure(
                &format!("daemon exited during startup ({status})"),
                stderr_path,
                log_path,
                log_offset,
            ));
        }
        sleep(SOCKET_POLL).await;
    }

    Err(start_failure(
        "daemon failed to start: no socket after 4 seconds",
        stderr_path,
        log_path,
        log_offset,
    ))
}

const FAILURE_TAIL_LINES: usize = 15;

/// The last lines of `text`, trimmed.
fn tail_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// The report a daemon that failed to start printed (`Error: ...` and what
/// follows it), whole up to a bound: a config error names its file and line
/// first and its traceback after, so the last lines alone would lose the
/// part that matters.
fn error_report(stderr: &str) -> Option<String> {
    const REPORT_LINES: usize = 40;
    let start = stderr
        .lines()
        .position(|line| line.starts_with("Error: "))?;
    let lines: Vec<&str> = stderr
        .lines()
        .skip(start)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let mut report = lines[..lines.len().min(REPORT_LINES)].join("\n");
    if lines.len() > REPORT_LINES {
        report.push_str("\n...");
    }
    Some(report)
}

/// An error that carries why the daemon did not come up: its stderr, or
/// failing that what it logged since `log_offset`.
fn start_failure(
    summary: &str,
    stderr_path: &Path,
    log_path: &Path,
    log_offset: u64,
) -> anyhow::Error {
    let stderr = std::fs::read_to_string(stderr_path).unwrap_or_default();
    let stderr = error_report(&stderr).unwrap_or_else(|| tail_lines(&stderr, FAILURE_TAIL_LINES));
    if !stderr.is_empty() {
        return anyhow!(
            "{summary}\ndaemon stderr ({}):\n{stderr}",
            stderr_path.display()
        );
    }
    let log = std::fs::read(log_path).unwrap_or_default();
    let fresh = log.get(log_offset as usize..).unwrap_or(&[]);
    let fresh = tail_lines(&String::from_utf8_lossy(fresh), FAILURE_TAIL_LINES);
    if !fresh.is_empty() {
        return anyhow!("{summary}\ndaemon log ({}):\n{fresh}", log_path.display());
    }
    anyhow!(
        "{summary}\nthe daemon wrote nothing; see {}",
        log_path.display()
    )
}

/// An exclusive `flock` on a file, held while one caller launches the
/// daemon. The kernel drops it when the holder exits, so a crashed launcher
/// cannot leave it locked.
struct LaunchLock {
    _file: std::fs::File,
}

impl LaunchLock {
    /// A launch takes a few seconds at most. A wait past this means the
    /// holder is stuck, and failing is better than hanging a client.
    const WAIT: Duration = Duration::from_secs(30);

    async fn acquire(path: &Path) -> Result<Self> {
        use std::os::fd::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        let deadline = tokio::time::Instant::now() + Self::WAIT;
        loop {
            // SAFETY: the fd is open for the duration of the call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::WouldBlock {
                return Err(err.into());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(anyhow!(
                    "another client is starting the daemon and has not finished"
                ));
            }
            sleep(Duration::from_millis(25)).await;
        }
    }
}

/// What a running daemon reports about itself over `GetVersion`.
pub struct DaemonInfo {
    pub version: String,
    /// Sessions with an in-flight turn; `None` from older daemons.
    pub active_turns: Option<usize>,
    /// Open client connections, including the querying one; `None`
    /// from older daemons.
    pub attached_clients: Option<usize>,
}

/// Connect to the daemon socket, send `GetVersion`, and return what the
/// daemon reports. A daemon of the previous protocol is asked the way it
/// understands. Returns `None` if the daemon is unreachable or does not
/// support the `GetVersion` request (older daemon).
pub async fn query_daemon_info(socket_path: &Path) -> Option<DaemonInfo> {
    match crate::client::DaemonClient::connect_quiet(socket_path).await {
        Ok(client) => {
            let events = client.request(ClientRequest::GetVersion).await.ok()?;
            events.into_iter().find_map(daemon_info)
        }
        Err(_) => query_protocol_1(socket_path).await,
    }
}

/// `GetVersion` as a protocol 1 daemon reads it: one request line, one
/// event line back.
async fn query_protocol_1(socket_path: &Path) -> Option<DaemonInfo> {
    let stream = UnixStream::connect(socket_path).await.ok()?;
    let (read_half, mut write_half) = stream.into_split();

    let request = encode_line(&ClientRequest::GetVersion).ok()?;
    write_half.write_all(request.as_bytes()).await.ok()?;
    write_half.flush().await.ok()?;

    let reader = BufReader::new(read_half);
    let mut lines = reader.lines();
    let line = lines.next_line().await.ok()??;
    daemon_info(decode_line(&line).ok()?)
}

fn daemon_info(event: ServerEvent) -> Option<DaemonInfo> {
    match event {
        ServerEvent::VersionInfo {
            version,
            active_turns,
            attached_clients,
            ..
        } => Some(DaemonInfo {
            version,
            active_turns,
            attached_clients,
        }),
        _ => None,
    }
}

async fn probe_socket(path: &Path) -> bool {
    UnixStream::connect(path).await.is_ok()
}

pub async fn read_pid(paths: &DaemonPaths) -> Result<Option<u32>> {
    if !tokio::fs::try_exists(&paths.pid_path)
        .await
        .unwrap_or(false)
    {
        return Ok(None);
    }

    let contents = tokio::fs::read_to_string(&paths.pid_path).await?;
    Ok(Some(contents.trim().parse()?))
}

pub async fn cleanup_state(paths: &DaemonPaths) -> Result<()> {
    if tokio::fs::try_exists(&paths.socket_path)
        .await
        .unwrap_or(false)
    {
        let _ = tokio::fs::remove_file(&paths.socket_path).await;
    }

    if tokio::fs::try_exists(&paths.pid_path)
        .await
        .unwrap_or(false)
    {
        let _ = tokio::fs::remove_file(&paths.pid_path).await;
    }

    Ok(())
}

/// Whether a process with this id is running. A zombie is not: it has died
/// and only waits for its parent to collect it, but `kill(pid, 0)` still
/// succeeds on it. A daemon killed under the client that started it stays a
/// zombie for as long as that client lives.
///
/// `auth` keeps a private copy of its own.
pub fn pid_exists(pid: u32) -> bool {
    if unsafe { libc::kill(pid as i32, 0) } != 0 {
        return false;
    }
    !is_zombie(pid)
}

fn is_zombie(pid: u32) -> bool {
    // `pid (comm) S ...`: the name may hold spaces and parentheses, so the
    // state follows the last closing parenthesis. Without /proc the process
    // counts as alive.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let after = &stat[stat.rfind(')')? + 1..];
            after.trim_start().chars().next()
        })
        == Some('Z')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::UnixListener;

    fn paths_in(dir: &Path) -> DaemonPaths {
        rb_testing::assert_socket_path(&dir.join("rustbucket.sock"));
        DaemonPaths {
            data_dir: dir.to_path_buf(),
            socket_path: dir.join("rustbucket.sock"),
            pid_path: dir.join("rustbucket.pid"),
            lock_path: dir.join("rustbucket.lock"),
            log_path: dir.join("logs/rustbucket.log"),
            stderr_path: dir.join("logs/daemon-stderr.log"),
        }
    }

    #[test]
    fn activation_journal_fences_launch_and_selects_retained_bytes() {
        use sha2::{Digest, Sha256};
        let dir = rb_testing::TestDir::new();
        std::fs::create_dir(dir.join("handoff")).unwrap();
        let old = dir.join("old");
        let new = dir.join("new");
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        let mut journal = serde_json::json!({
            "version": 1, "phase": "starting",
            "old": {"path": old, "sha256": format!("{:x}", Sha256::digest(b"old"))},
            "candidate": {"path": new, "sha256": format!("{:x}", Sha256::digest(b"new"))},
        });
        let save = |j: &serde_json::Value| {
            std::fs::write(
                dir.join("handoff/journal.json"),
                serde_json::to_vec(j).unwrap(),
            )
            .unwrap()
        };
        save(&journal);
        assert!(active_program(&dir).is_err());
        journal["phase"] = "committed".into();
        save(&journal);
        assert_eq!(active_program(&dir).unwrap(), Some(new.clone()));
        std::fs::write(&new, b"changed").unwrap();
        assert!(active_program(&dir).is_err());
        journal["phase"] = "rolled_back".into();
        save(&journal);
        assert_eq!(active_program(&dir).unwrap(), Some(old));
    }

    /// Regression: clients that lost the daemon together each launched one.
    /// The fake launch binds the socket a moment after it is called, as a
    /// daemon takes a moment to start.
    #[tokio::test]
    async fn concurrent_launches_start_one_daemon() {
        let dir = rb_testing::TestDir::new();
        let paths = paths_in(dir.path());
        let launched = Arc::new(AtomicUsize::new(0));
        let listeners = Arc::new(std::sync::Mutex::new(Vec::new()));

        let mut calls = Vec::new();
        for _ in 0..6 {
            let paths = paths.clone();
            let launched = launched.clone();
            let listeners = listeners.clone();
            calls.push(tokio::spawn(async move {
                ensure_running_with(&paths, |paths, _stderr| {
                    launched.fetch_add(1, Ordering::SeqCst);
                    let path = paths.socket_path.clone();
                    let listeners = listeners.clone();
                    tokio::spawn(async move {
                        sleep(Duration::from_millis(150)).await;
                        let listener = UnixListener::bind(&path).unwrap();
                        listeners.lock().unwrap().push(listener);
                    });
                    Ok(None)
                })
                .await
            }));
        }
        for call in calls {
            call.await.unwrap().expect("every caller finds a daemon");
        }
        assert_eq!(launched.load(Ordering::SeqCst), 1);
    }

    /// Regression: the program was read once at startup, so a binary deleted
    /// during a session could not relaunch its daemon on a reconnect.
    #[tokio::test]
    async fn a_resolving_launcher_names_its_program_at_each_launch() {
        let dir = rb_testing::TestDir::new();
        let paths = paths_in(dir.path());
        let program = Arc::new(std::sync::Mutex::new(PathBuf::from("true")));
        let calls = Arc::new(AtomicUsize::new(0));
        let launcher = {
            let program = program.clone();
            let calls = calls.clone();
            DaemonLauncher::resolving(
                move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(program.lock().unwrap().clone())
                },
                ["server"],
            )
        };
        assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing resolved yet");

        let stderr = || std::fs::File::create(dir.path().join("err")).unwrap();
        let mut child = spawn_daemon(&paths, &launcher, stderr()).unwrap().unwrap();
        child.wait().await.unwrap();

        *program.lock().unwrap() = dir.path().join("gone");
        let error = spawn_daemon(&paths, &launcher, stderr()).unwrap_err();
        assert!(error.to_string().contains("No such file"), "{error}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// Regression: a failing program lookup refused to start the TUI even
    /// when a daemon already answered.
    #[tokio::test]
    async fn a_running_daemon_needs_no_program() {
        let dir = rb_testing::TestDir::new();
        let paths = paths_in(dir.path());
        let _daemon = UnixListener::bind(&paths.socket_path).unwrap();
        let launcher = DaemonLauncher::resolving(|| Err(anyhow!("no executable")), ["server"]);
        ensure_daemon_running(&paths, &launcher)
            .await
            .expect("the answering daemon is used");
    }
}

#[cfg(test)]
mod start_tests {
    use super::*;

    #[test]
    fn a_start_failure_quotes_stderr() {
        let dir = rb_testing::TestDir::new();
        let stderr = dir.path().join("err");
        std::fs::write(&stderr, "boot\nError: address in use\n").unwrap();
        let message = start_failure("failed", &stderr, &dir.path().join("log"), 0).to_string();
        assert!(message.contains("address in use"), "{message}");
    }

    #[test]
    fn a_start_failure_keeps_the_head_of_a_long_error_report() {
        let dir = tempfile::tempdir().unwrap();
        let stderr = dir.path().join("err");
        let mut text = String::from("Error: the config failed to load:\n  /c/init.lua:7: boom\n");
        for depth in 0..30 {
            text.push_str(&format!("\tin function 'f{depth}'\n"));
        }
        std::fs::write(&stderr, text).unwrap();
        let message = start_failure("failed", &stderr, &dir.path().join("log"), 0).to_string();
        assert!(message.contains("/c/init.lua:7: boom"), "{message}");
        assert!(message.contains("f29"), "{message}");
    }

    #[test]
    fn a_start_failure_falls_back_to_the_new_part_of_the_log() {
        let dir = rb_testing::TestDir::new();
        let log = dir.path().join("log");
        let old = "old line from an earlier run\n";
        std::fs::write(&log, format!("{old}panic: bad config\n")).unwrap();
        let message =
            start_failure("failed", &dir.path().join("none"), &log, old.len() as u64).to_string();
        assert!(message.contains("bad config"), "{message}");
        assert!(!message.contains("earlier run"), "{message}");
    }

    #[test]
    fn a_silent_failure_points_at_the_log() {
        let dir = rb_testing::TestDir::new();
        let message =
            start_failure("failed", &dir.path().join("a"), &dir.path().join("log"), 0).to_string();
        assert!(message.contains("wrote nothing"), "{message}");
        assert!(message.contains("log"), "{message}");
    }

    #[test]
    fn a_process_is_alive_until_it_exits() {
        assert!(pid_exists(std::process::id()));
    }

    /// Regression: a daemon killed under the client that spawned it stayed
    /// "running" while unreaped, so the client's reconnect waited on a socket
    /// that would never answer and gave up.
    #[test]
    fn an_unreaped_dead_child_is_not_running() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        // Not waited on yet: it exits and stays a zombie.
        for _ in 0..200 {
            if !pid_exists(pid) {
                break;
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test sleeps instead of waiting on a signal"
            )]
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!pid_exists(pid));
        child.wait().unwrap();
        assert!(!pid_exists(pid));
    }
}
