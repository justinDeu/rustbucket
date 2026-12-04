//! The execution substrate: every process the daemon starts goes through one
//! [`Exec`].
//!
//! A [`ProcessSpec`] says what to run, where, with which environment and why
//! ([`ExecPurpose`]). An [`Exec`] holds one [`ExecBackend`], which starts the
//! process, and an ordered chain of [`ExecWrapper`]s, which rewrite the spec
//! first. A sandbox launcher is a wrapper (an argv prefix and variables). A
//! remote runner is a backend. Core names neither.
//!
//! [`LocalBackend`] starts the process on this machine in a process group of
//! its own. Production Linux daemons instead inject the bounded supervisor in
//! [`crate::exec_supervisor`], while tests and non-Linux hosts retain this
//! explicit local fallback.
//!
//! [`Exec::capture`] runs a process to its end with capped output, a timeout
//! and kill-on-cancel. [`Exec::run`] is the same drive with live output and
//! with the option to hand back a shell that left processes running, which
//! the shell tool turns into a background job.

use crate::limits::MAX_STREAM_BYTES;
use crate::live_output::LiveOutput;
use async_trait::async_trait;
use futures_util::FutureExt;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// Environment a shell call gets so nothing waits for a person: no pager, no
/// editor, no terminal prompt for git. They replace what the daemon was
/// started with, since the daemon's own `PAGER` is the one a person set for
/// their terminal.
pub const NON_INTERACTIVE_ENV: [(&str, &str); 7] = [
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("MANPAGER", "cat"),
    ("EDITOR", "true"),
    ("VISUAL", "true"),
    ("GIT_EDITOR", "true"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

/// Variables a shell command inherits from the daemon in `auto` and `plan`
/// mode, besides `LC_*`: what a login shell, git, cargo, a compiler and the
/// usual development tools need to find their way. None is a secret.
/// `rb.opt.shell.env_passthrough` adds names.
pub const SHELL_ENV_ALLOW: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TERM",
    "SHELL",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "SSH_AUTH_SOCK",
    "GPG_AGENT_INFO",
    "GPG_TTY",
    "GNUPGHOME",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "EDITOR",
    "VISUAL",
    "COLORTERM",
    "NO_COLOR",
    "TERMINFO",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "GOPATH",
    "GOROOT",
    "GOBIN",
    "GOFLAGS",
    "JAVA_HOME",
    "NVM_DIR",
    "NODE_PATH",
    "PNPM_HOME",
    "BUN_INSTALL",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "PYENV_ROOT",
    "KUBECONFIG",
    "DOCKER_HOST",
    "HOSTNAME",
    "MANPATH",
    "PKG_CONFIG_PATH",
    "RUSTFLAGS",
    "CARGO_TARGET_DIR",
];

/// True when `name` looks like a credential: removed from every shell
/// command in every mode unless `rb.opt.shell.env_passthrough` names it.
/// Case-insensitive.
pub fn looks_secret(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    const PREFIXES: [&str; 5] = ["ANTHROPIC_", "OPENAI_", "ZAI_", "GEMINI_", "GOOGLE_API_"];
    const SUFFIXES: [&str; 8] = [
        "_API_KEY",
        "_APIKEY",
        "_TOKEN",
        "_SECRET",
        "_SECRET_KEY",
        "_PASSWORD",
        "_PASSWD",
        "_PRIVATE_KEY",
    ];
    const EXACT: [&str; 6] = [
        "AWS_SESSION_TOKEN",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "GITLAB_TOKEN",
        "NPM_TOKEN",
        "HF_TOKEN",
    ];
    PREFIXES.iter().any(|p| n.starts_with(p))
        || SUFFIXES.iter().any(|s| n.ends_with(s))
        || n.contains("_ACCESS_KEY")
        || n == "CARGO_REGISTRY_TOKEN"
        || EXACT.contains(&n.as_str())
}

/// Cleans the daemon's environment for the processes a shell call starts:
/// the `shell` tool, background jobs and monitor checks. Names that look
/// like secrets are always removed. When `strict` (`auto` and `plan` mode,
/// where nobody reads the command first) everything outside
/// [`SHELL_ENV_ALLOW`] and `LC_*` goes too. A configured passthrough name
/// stays, and a name the spec itself sets stays.
pub struct ShellEnvGuard {
    passthrough: Vec<OsString>,
    strict: StrictMode,
}

/// Decides per process whether the full scrub applies.
type StrictMode = Box<dyn Fn() -> bool + Send + Sync>;

impl ShellEnvGuard {
    /// A guard that always scrubs fully.
    pub fn new(passthrough: Vec<String>) -> Self {
        Self::with_strict(passthrough, || true)
    }

    /// A guard that scrubs fully only while `strict` answers true.
    pub fn with_strict(
        passthrough: Vec<String>,
        strict: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            passthrough: passthrough.into_iter().map(OsString::from).collect(),
            strict: Box::new(strict),
        }
    }

    fn allows(&self, name: &std::ffi::OsStr, strict: bool) -> bool {
        if self.passthrough.iter().any(|kept| kept == name) {
            return true;
        }
        let text = name.to_string_lossy();
        if looks_secret(&text) {
            return false;
        }
        !strict || text.starts_with("LC_") || SHELL_ENV_ALLOW.contains(&text.as_ref())
    }

    /// `spec` with every name of `daemon_env` this guard does not allow
    /// removed.
    pub fn scrub(
        &self,
        mut spec: ProcessSpec,
        daemon_env: impl Iterator<Item = OsString>,
    ) -> ProcessSpec {
        let strict = (self.strict)();
        // A login shell sources /etc/profile and ~/.profile, which can
        // export again what the scrub removed. Where the scrub is strict the
        // command runs in a plain `sh -c`; `regular` and `allow` keep the
        // login shell for the user's PATH.
        if strict && spec.program == "sh" && spec.args.first().is_some_and(|arg| arg == "-lc") {
            spec.args[0] = OsString::from("-c");
        }
        for name in daemon_env.filter(|name| !self.allows(name, strict)) {
            if !spec.env.remove.contains(&name) {
                spec.env.remove.push(name);
            }
        }
        spec
    }
}

impl ExecWrapper for ShellEnvGuard {
    fn wrap(&self, spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        let shell = matches!(
            &spec.purpose,
            ExecPurpose::Tool { name } if name == "shell"
        ) || matches!(spec.purpose, ExecPurpose::Monitor);
        if !shell {
            return Ok(spec);
        }
        Ok(self.scrub(spec, std::env::vars_os().map(|(name, _)| name)))
    }
}

/// What changes in the environment a process inherits from the daemon.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnvPolicy {
    /// Set on top of the daemon's environment.
    pub set: BTreeMap<OsString, OsString>,
    /// Removed from it. A name in `set` wins.
    pub remove: Vec<OsString>,
}

impl EnvPolicy {
    pub fn set(&mut self, name: impl Into<OsString>, value: impl Into<OsString>) {
        self.set.insert(name.into(), value.into());
    }
}

/// What a process gets on its standard input.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum StdinSpec {
    /// End of file: a command that reads it does not wait for the daemon's
    /// own input.
    #[default]
    Null,
    /// A pipe the caller writes to through [`ProcessHandle::take_stdin`].
    Piped,
    /// These bytes, then end of file. [`Exec::capture`] and [`Exec::run`]
    /// write them. A bare [`Exec::spawn`] opens the pipe and leaves the
    /// writing to the caller.
    Bytes(Vec<u8>),
}

/// Why a process starts. A wrapper that applies to some kinds only reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecPurpose {
    /// A tool call: the tool's name, `shell` for commands and jobs.
    Tool { name: String },
    /// A command hook.
    Hook,
    /// A check of a monitor.
    Monitor,
    /// A stdio MCP server.
    McpServer,
    /// Anything else the daemon runs on its own account: a headers helper.
    Helper,
}

/// One process to run.
#[derive(Clone, Debug)]
pub struct ProcessSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: EnvPolicy,
    pub stdin: StdinSpec,
    /// How long [`Exec::capture`] lets it run before the process group is
    /// killed. `None` is no limit.
    pub timeout: Option<Duration>,
    /// The most bytes kept of each of stdout and stderr. Reading goes on past
    /// it so the process never blocks on a full pipe.
    pub max_output_bytes: usize,
    pub purpose: ExecPurpose,
}

impl ProcessSpec {
    pub fn new(
        program: impl Into<OsString>,
        cwd: impl Into<PathBuf>,
        purpose: ExecPurpose,
    ) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            env: EnvPolicy::default(),
            stdin: StdinSpec::Null,
            timeout: None,
            max_output_bytes: MAX_STREAM_BYTES,
            purpose,
        }
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn purpose(mut self, purpose: ExecPurpose) -> Self {
        self.purpose = purpose;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn stdin(mut self, stdin: StdinSpec) -> Self {
        self.stdin = stdin;
        self
    }

    pub fn max_output_bytes(mut self, max: usize) -> Self {
        self.max_output_bytes = max;
        self
    }
}

/// `sh -lc <command>` in `cwd` (`sh -c` where [`ShellEnvGuard`] scrubs
/// strictly), with the non-interactive environment of
/// [`NON_INTERACTIVE_ENV`]. What the shell tool, background jobs and monitor
/// checks run. The purpose is the `shell` tool's, and a caller with another
/// reason (a monitor) sets it.
pub fn shell_spec(command: &str, cwd: &Path) -> ProcessSpec {
    let mut spec = ProcessSpec::new(
        "sh",
        cwd,
        ExecPurpose::Tool {
            name: "shell".to_string(),
        },
    )
    .args(["-lc", command]);
    for (name, value) in NON_INTERACTIVE_ENV {
        spec.env.set(name, value);
    }
    spec
}

/// Why a process did not start.
#[derive(Debug)]
pub enum ExecError {
    /// The backend could not start it.
    Spawn {
        program: OsString,
        source: std::io::Error,
    },
    /// A wrapper refused or could not rewrite the spec.
    Wrap(String),
    /// The started process misbehaved: it has no process id, a pipe is gone.
    Process(String),
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { program, source } => {
                write!(f, "cannot start {}: {source}", program.to_string_lossy())
            }
            Self::Wrap(reason) => write!(f, "cannot start the process: {reason}"),
            Self::Process(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for ExecError {}

/// A signal to a process group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
}

/// The part of a process other tasks may use while one task waits on it:
/// signal its whole group, ask whether anything is left in it.
pub trait ProcessControl: Send + Sync {
    fn signal(&self, signal: Signal);
    /// True while any process is left in the group.
    fn group_alive(&self) -> bool;
}

/// A started process.
#[async_trait]
pub trait ProcessHandle: Send {
    /// The process-group identifier, when the backend has one.
    fn pid(&self) -> Option<u32>;
    fn control(&self) -> Arc<dyn ProcessControl>;
    fn take_stdin(&mut self) -> Option<BoxWrite>;
    fn take_stdout(&mut self) -> Option<BoxRead>;
    fn take_stderr(&mut self) -> Option<BoxRead>;
    /// Wait for the command to exit, not all its descendants. Safe to drop and call again.
    async fn wait(&mut self) -> std::io::Result<ExitStatus>;
    /// How the command ended, once it has. `None` while it runs.
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>>;
}

/// Starts processes.
#[async_trait]
pub trait ExecBackend: Send + Sync {
    async fn spawn(&self, spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, ExecError>;
}

/// Rewrites a spec before the backend starts it: the seam a sandbox launcher
/// uses.
pub trait ExecWrapper: Send + Sync {
    fn wrap(&self, spec: ProcessSpec) -> Result<ProcessSpec, ExecError>;
}

/// One backend and an ordered chain of wrappers. Cheap to clone: a session,
/// a monitor and a hook all hold the same one.
#[derive(Clone)]
pub struct Exec {
    backend: Arc<dyn ExecBackend>,
    wrappers: Vec<Arc<dyn ExecWrapper>>,
}

impl Default for Exec {
    fn default() -> Self {
        Self::local()
    }
}

impl Exec {
    /// Run on this machine, with no wrappers.
    pub fn local() -> Self {
        Self::with_backend(Arc::new(LocalBackend))
    }

    pub fn with_backend(backend: Arc<dyn ExecBackend>) -> Self {
        Self {
            backend,
            wrappers: Vec::new(),
        }
    }

    /// Add a wrapper at the end of the chain. Wrappers rewrite the spec in
    /// the order they were added, so the last one added is the outermost: a
    /// prefix it adds ends up in front of the others.
    pub fn with_wrapper(mut self, wrapper: Arc<dyn ExecWrapper>) -> Self {
        self.wrappers.push(wrapper);
        self
    }

    /// The spec after every wrapper has seen it.
    pub fn wrap(&self, mut spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        for wrapper in &self.wrappers {
            spec = wrapper.wrap(spec)?;
        }
        Ok(spec)
    }

    /// Start a process and hand it over. The caller owns what happens next:
    /// reading, waiting, signalling.
    pub async fn spawn(&self, spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, ExecError> {
        self.backend.spawn(self.wrap(spec)?).await
    }

    /// Run a process to its end, to its timeout, or to the cancel token.
    pub async fn capture(
        &self,
        spec: ProcessSpec,
        cancel: Option<&CancellationToken>,
    ) -> Result<ExecOutcome, ExecError> {
        match self
            .run(
                spec,
                RunOptions {
                    cancel,
                    live: None,
                    linger: false,
                },
            )
            .await?
        {
            Run::Finished(outcome) => Ok(outcome),
            Run::Lingering(_) => Err(ExecError::Process(
                "a run that cannot linger lingered".to_string(),
            )),
        }
    }

    /// [`Exec::capture`] that also hands every byte to `options.live` and
    /// that can return a shell that exited and left processes behind.
    pub async fn run(&self, spec: ProcessSpec, options: RunOptions<'_>) -> Result<Run, ExecError> {
        let timeout = spec.timeout;
        let cap = spec.max_output_bytes;
        let input = match &spec.stdin {
            StdinSpec::Bytes(bytes) => Some(bytes.clone()),
            _ => None,
        };
        let mut handle = self.spawn(spec).await?;
        let stdin = handle.take_stdin();
        let stdout = handle
            .take_stdout()
            .unwrap_or_else(|| Box::new(tokio::io::empty()));
        let stderr = handle
            .take_stderr()
            .unwrap_or_else(|| Box::new(tokio::io::empty()));
        drive(
            handle,
            Pipes {
                stdin,
                input,
                stdout,
                stderr,
            },
            Limits { timeout, cap },
            options,
        )
        .await
    }
}

/// How [`Exec::run`] is driven.
#[derive(Clone, Copy)]
pub struct RunOptions<'a> {
    /// Kill the process group as soon as it fires.
    pub cancel: Option<&'a CancellationToken>,
    /// Every read, for the person watching.
    pub live: Option<&'a LiveOutput>,
    /// When the leader exits and something it started still holds the pipes
    /// (or the group), return [`Run::Lingering`] instead of waiting or
    /// killing. The caller must have somewhere to put it. A command that
    /// outlives its timeout is killed either way: the timeout is what bounds
    /// a hung command.
    pub linger: bool,
}

/// One captured output stream: the bytes kept and whether any were dropped
/// at the cap.
#[derive(Clone, Debug, Default)]
pub struct Stream {
    pub bytes: Vec<u8>,
    pub truncated: bool,
    cap: usize,
}

impl Stream {
    /// Lossily decodes the bytes, trims surrounding whitespace, and appends a
    /// marker when output was dropped at the cap.
    pub fn text(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.bytes).trim().to_string();
        if self.truncated {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!(
                "<output truncated: exceeded {}-byte cap>",
                self.cap
            ));
        }
        text
    }
}

/// A process that ran to its end.
#[derive(Clone, Debug)]
pub struct Capture {
    pub exit: ExitStatus,
    pub stdout: Stream,
    pub stderr: Stream,
}

/// What a process had written when it was stopped.
#[derive(Clone, Debug)]
pub struct Partial {
    pub stdout: Stream,
    pub stderr: Stream,
}

/// How a captured process ended.
#[derive(Clone, Debug)]
pub enum ExecOutcome {
    Completed(Capture),
    /// The timeout fired and the process group was killed.
    TimedOut(Partial),
    /// The cancel token fired and the process group was killed.
    Cancelled(Partial),
}

/// A leader that exited with processes still running behind it.
pub struct Lingering {
    pub handle: Box<dyn ProcessHandle>,
    pub stdout: BoxRead,
    pub stderr: BoxRead,
    /// The leader's own exit status.
    pub exit: ExitStatus,
    /// What the command had written when it was handed over.
    pub partial: Partial,
}

pub enum Run {
    Finished(ExecOutcome),
    Lingering(Box<Lingering>),
}

struct Pipes {
    stdin: Option<BoxWrite>,
    input: Option<Vec<u8>>,
    stdout: BoxRead,
    stderr: BoxRead,
}

struct Limits {
    timeout: Option<Duration>,
    cap: usize,
}

/// How long a killed command's pipes are drained for the output it wrote
/// before the kill. The group is dead by then, so end of file normally comes
/// in milliseconds. The bound only matters when a descendant left the group
/// and still holds a pipe open.
const KILL_DRAIN_GRACE: Duration = Duration::from_millis(250);

/// How long after the leader exits its output pipes get to close before the
/// processes still holding them count as left behind. Commands that end close
/// the pipes within microseconds of exiting.
const LINGER_GRACE: Duration = Duration::from_millis(750);

/// Reads from `reader` until end of file into `out`, keeping at most the
/// stream's cap. Bytes beyond it are drained and dropped so the process does
/// not block on a full pipe. `out` belongs to the caller so the bytes read so
/// far survive when the read is abandoned on timeout or cancel. Every read
/// also goes to `live`, which has its own, much smaller, bound.
async fn read_capped<R: AsyncRead + Unpin + ?Sized>(
    reader: &mut R,
    out: &mut Stream,
    live: Option<&LiveOutput>,
) -> std::io::Result<()> {
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if let Some(live) = live {
            live.push(&chunk[..n]);
        }
        if out.bytes.len() < out.cap {
            let take = (out.cap - out.bytes.len()).min(n);
            out.bytes.extend_from_slice(&chunk[..take]);
            if take < n {
                out.truncated = true;
            }
        } else {
            out.truncated = true;
        }
    }
    Ok(())
}

/// Resolves when `cancel` fires. Never resolves when there is no token.
async fn cancelled(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn feed(stdin: Option<BoxWrite>, input: Option<Vec<u8>>) {
    let Some(mut stdin) = stdin else { return };
    if let Some(bytes) = input {
        // A program that never reads its input closes the pipe early.
        let _ = stdin.write_all(&bytes).await;
    }
    let _ = stdin.shutdown().await;
}

async fn drive(
    mut handle: Box<dyn ProcessHandle>,
    pipes: Pipes,
    limits: Limits,
    options: RunOptions<'_>,
) -> Result<Run, ExecError> {
    let Pipes {
        stdin,
        input,
        mut stdout,
        mut stderr,
    } = pipes;
    let RunOptions {
        cancel,
        live,
        linger,
    } = options;
    let control = handle.control();

    enum Stop {
        Exited(ExitStatus),
        /// The leader exited and something it started still holds the pipes.
        Lingering(ExitStatus),
        TimedOut,
        Cancelled,
    }

    // The capture buffers live outside the collect future, so a run stopped
    // by timeout or cancel still has what was read up to that point.
    let mut out = Stream {
        cap: limits.cap,
        ..Stream::default()
    };
    let mut err = Stream {
        cap: limits.cap,
        ..Stream::default()
    };

    let stop = {
        // Read both pipes concurrently while waiting on the process, capping
        // each stream so volume, not just wall-clock time, is bounded.
        let readers = async {
            let (o, e, ()) = tokio::join!(
                read_capped(&mut stdout, &mut out, live),
                read_capped(&mut stderr, &mut err, live),
                feed(stdin, input),
            );
            o?;
            e?;
            std::io::Result::Ok(())
        };
        let collect = async {
            let mut readers = std::pin::pin!(readers.fuse());
            let mut wait = std::pin::pin!(handle.wait().fuse());
            let mut exit: Option<ExitStatus> = None;
            let mut readers_done = false;
            // Set when the leader exits and there is somewhere to send what
            // it left behind.
            let mut linger_until: Option<tokio::time::Instant> = None;
            loop {
                tokio::select! {
                    status = &mut wait, if exit.is_none() => {
                        exit = Some(status.map_err(|e| ExecError::Process(
                            format!("cannot wait for the process: {e}")
                        ))?);
                        if linger {
                            linger_until = Some(tokio::time::Instant::now() + LINGER_GRACE);
                        }
                    }
                    done = &mut readers, if !readers_done => {
                        done.map_err(|e| ExecError::Process(
                            format!("cannot read the process output: {e}")
                        ))?;
                        readers_done = true;
                    }
                    () = tokio::time::sleep_until(
                        linger_until.unwrap_or_else(tokio::time::Instant::now)
                    ), if linger_until.is_some() && !readers_done => {
                        if let Some(status) = exit {
                            return Ok(Stop::Lingering(status));
                        }
                    }
                }
                if let (Some(status), true) = (exit, readers_done) {
                    return Ok(Stop::Exited(status));
                }
            }
        };
        tokio::pin!(collect);

        let limited = async {
            match limits.timeout {
                Some(limit) => match tokio::time::timeout(limit, &mut collect).await {
                    Ok(stop) => stop,
                    Err(_) => Ok(Stop::TimedOut),
                },
                None => (&mut collect).await,
            }
        };
        let stop = tokio::select! {
            biased;
            () = cancelled(cancel) => Stop::Cancelled,
            result = limited => result?,
        };
        // Only a leader that exited with processes left behind can go on.
        // A timeout always kills.
        let keep_running = linger && matches!(stop, Stop::Lingering(_));
        if !matches!(stop, Stop::Exited(_)) && !keep_running {
            // SIGKILL the whole group so the command and its descendants are
            // reaped, then keep reading: the pipes reach end of file once
            // every writer is dead, which picks up the output written before
            // the kill. Bounded, because a descendant that left the group can
            // hold a pipe open indefinitely.
            control.signal(Signal::Kill);
            let _ = tokio::time::timeout(KILL_DRAIN_GRACE, &mut collect).await;
        }
        stop
    };

    // A leader that exited with its pipes closed (`server > log 2>&1 &`) has
    // no process holding them, so only the group shows what it left behind.
    // The pipes are at end of file, and a job's readers return at once.
    let stop = match stop {
        Stop::Exited(exit) if linger && control.group_alive() => Stop::Lingering(exit),
        other => other,
    };

    if let Stop::Lingering(exit) = &stop
        && linger
    {
        return Ok(Run::Lingering(Box::new(Lingering {
            handle,
            stdout,
            stderr,
            exit: *exit,
            partial: Partial {
                stdout: out,
                stderr: err,
            },
        })));
    }

    Ok(Run::Finished(match stop {
        Stop::Exited(exit) | Stop::Lingering(exit) => ExecOutcome::Completed(Capture {
            exit,
            stdout: out,
            stderr: err,
        }),
        Stop::TimedOut => ExecOutcome::TimedOut(Partial {
            stdout: out,
            stderr: err,
        }),
        Stop::Cancelled => ExecOutcome::Cancelled(Partial {
            stdout: out,
            stderr: err,
        }),
    }))
}

/// Starts processes on this machine.
pub struct LocalBackend;

#[async_trait]
impl ExecBackend for LocalBackend {
    async fn spawn(&self, spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, ExecError> {
        let mut command = std::process::Command::new(&spec.program);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // The group leader's pid is the group's id, which is how the
            // whole tree is signalled when a command times out, is cancelled
            // or ends as a job.
            .process_group(0);
        command.stdin(match &spec.stdin {
            StdinSpec::Null => Stdio::null(),
            StdinSpec::Piped | StdinSpec::Bytes(_) => Stdio::piped(),
        });
        for name in &spec.env.remove {
            command.env_remove(name);
        }
        command.envs(&spec.env.set);
        die_with_daemon(&mut command);
        let mut child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| ExecError::Spawn {
                program: spec.program.clone(),
                source,
            })?;
        let pgid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        Ok(Box::new(LocalHandle {
            child,
            control: Arc::new(GroupControl { pgid }),
            stdin,
            stdout,
            stderr,
        }))
    }
}

/// Make the kernel kill `command`'s process when the daemon dies without
/// cleaning up (SIGKILL, a crash), instead of leaving it behind. Descendants
/// the process starts are not covered: a graceful exit signals the whole
/// group.
///
/// The signal follows the thread that spawned the command, not the process.
/// Callers spawn from async tasks, which run on runtime worker threads that
/// live as long as the runtime.
fn die_with_daemon(command: &mut std::process::Command) {
    #[cfg(target_os = "linux")]
    // SAFETY: the closure runs between fork and exec and calls only `prctl`,
    // which is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = command;
}

struct GroupControl {
    pgid: Option<u32>,
}

impl ProcessControl for GroupControl {
    fn signal(&self, signal: Signal) {
        let Some(pgid) = self.pgid else { return };
        // Group 0 is the caller's own, and 1 is init's: never a command's.
        if pgid <= 1 {
            return;
        }
        let signal = match signal {
            Signal::Term => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
        };
        // SAFETY: `killpg` only sends a signal to the process group led by
        // `pgid`. An already-gone group is an ignored error.
        unsafe {
            libc::killpg(pgid as libc::pid_t, signal);
        }
    }

    fn group_alive(&self) -> bool {
        match self.pgid {
            Some(pgid) if pgid > 1 => {
                // SAFETY: signal 0 only checks that the group exists.
                unsafe { libc::killpg(pgid as libc::pid_t, 0) == 0 }
            }
            _ => false,
        }
    }
}

struct LocalHandle {
    child: tokio::process::Child,
    control: Arc<GroupControl>,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
}

#[async_trait]
impl ProcessHandle for LocalHandle {
    fn pid(&self) -> Option<u32> {
        self.control.pgid
    }

    fn control(&self) -> Arc<dyn ProcessControl> {
        self.control.clone()
    }

    fn take_stdin(&mut self) -> Option<BoxWrite> {
        self.stdin.take().map(|pipe| Box::new(pipe) as BoxWrite)
    }

    fn take_stdout(&mut self) -> Option<BoxRead> {
        self.stdout.take().map(|pipe| Box::new(pipe) as BoxRead)
    }

    fn take_stderr(&mut self) -> Option<BoxRead> {
        self.stderr.take().map(|pipe| Box::new(pipe) as BoxRead)
    }

    async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.child.wait().await
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A working directory that exists, for commands that write nothing.
    fn dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    async fn completed(exec: &Exec, spec: ProcessSpec) -> Capture {
        match exec.capture(spec, None).await.expect("runs") {
            ExecOutcome::Completed(capture) => capture,
            other => panic!("expected a completed run, got {other:?}"),
        }
    }

    /// Puts `prefix` in front of the command, as a sandbox launcher does, and
    /// records every spec it saw.
    struct Prefix {
        prefix: Vec<&'static str>,
        seen: Mutex<Vec<ProcessSpec>>,
    }

    impl Prefix {
        fn new(prefix: &[&'static str]) -> Arc<Self> {
            Arc::new(Self {
                prefix: prefix.to_vec(),
                seen: Mutex::new(Vec::new()),
            })
        }

        fn seen(&self) -> Vec<ProcessSpec> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl ExecWrapper for Prefix {
        fn wrap(&self, mut spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
            self.seen.lock().unwrap().push(spec.clone());
            let mut args: Vec<OsString> = self.prefix[1..].iter().map(OsString::from).collect();
            args.push(spec.program.clone());
            args.append(&mut spec.args);
            spec.program = OsString::from(self.prefix[0]);
            spec.args = args;
            Ok(spec)
        }
    }

    #[tokio::test]
    async fn a_wrapper_rewrites_the_spec_before_the_process_starts() {
        let wrapper = Prefix::new(&["env", "WRAPPED=yes"]);
        let exec = Exec::local().with_wrapper(wrapper.clone());
        let capture = completed(&exec, shell_spec("echo $WRAPPED", &dir())).await;
        assert_eq!(capture.stdout.text(), "yes");
        let seen = wrapper.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].program, "sh");
        assert_eq!(
            seen[0].purpose,
            ExecPurpose::Tool {
                name: "shell".to_string()
            }
        );
    }

    #[tokio::test]
    async fn the_last_wrapper_added_is_the_outermost() {
        let exec = Exec::local()
            .with_wrapper(Prefix::new(&["env", "ORDER=inner"]))
            .with_wrapper(Prefix::new(&["env", "ORDER=outer"]));
        let capture = completed(&exec, shell_spec("echo $ORDER", &dir())).await;
        // `env ORDER=outer env ORDER=inner sh ...`: the inner assignment is
        // made last.
        assert_eq!(capture.stdout.text(), "inner");
    }

    #[tokio::test]
    async fn a_wrapper_that_refuses_stops_the_process_from_starting() {
        struct Refuse;
        impl ExecWrapper for Refuse {
            fn wrap(&self, _: ProcessSpec) -> Result<ProcessSpec, ExecError> {
                Err(ExecError::Wrap("no sandbox here".to_string()))
            }
        }
        let exec = Exec::local().with_wrapper(Arc::new(Refuse));
        let err = exec
            .capture(shell_spec("touch /nonexistent/never", &dir()), None)
            .await
            .expect_err("refused");
        assert!(err.to_string().contains("no sandbox here"), "{err}");
    }

    #[tokio::test]
    async fn a_missing_program_names_itself() {
        let spec = ProcessSpec::new("rb-no-such-program", dir(), ExecPurpose::Helper);
        let err = Exec::local().spawn(spec).await.err().expect("no such file");
        let text = err.to_string();
        assert!(text.contains("rb-no-such-program"), "{text}");
    }

    #[tokio::test]
    async fn shell_calls_have_no_pager_or_editor() {
        let capture = completed(
            &Exec::local(),
            shell_spec(
                "echo \"$PAGER $GIT_PAGER $MANPAGER $EDITOR $VISUAL $GIT_EDITOR $GIT_TERMINAL_PROMPT\"",
                &dir(),
            ),
        )
        .await;
        assert_eq!(capture.stdout.text(), "cat cat cat true true true 0");
    }

    fn removed_by(guard: &ShellEnvGuard, names: &[&str]) -> Vec<String> {
        let names = names.iter().map(OsString::from);
        guard
            .scrub(shell_spec("true", &dir()), names)
            .env
            .remove
            .iter()
            .map(|n| n.to_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn strict_guard_removes_what_the_daemon_holds_beyond_the_allowlist() {
        let guard = ShellEnvGuard::new(vec!["KEEP_ME".to_string()]);
        let removed = removed_by(
            &guard,
            &[
                "PATH",
                "HOME",
                "LC_ALL",
                "SSH_AUTH_SOCK",
                "ZAI_API_KEY",
                "KEEP_ME",
                "CUSTOM_VAR",
                "PAGER",
            ],
        );
        assert_eq!(removed, ["ZAI_API_KEY", "CUSTOM_VAR", "PAGER"]);
        // Only shell calls are touched.
        let hook = ProcessSpec::new("true", dir(), ExecPurpose::Hook);
        assert!(guard.wrap(hook).unwrap().env.remove.is_empty());
    }

    #[tokio::test]
    async fn relaxed_guard_removes_only_secrets() {
        let guard = ShellEnvGuard::with_strict(vec!["ZAI_API_KEY".to_string()], || false);
        let removed = removed_by(
            &guard,
            &[
                "CUSTOM_VAR",
                "SSH_AUTH_SOCK",
                "ZAI_API_KEY",
                "OPENAI_BASE_URL",
                "my_service_token",
                "AWS_SECRET_ACCESS_KEY",
                "GH_TOKEN",
                "TOKENIZERS_PARALLELISM",
            ],
        );
        assert_eq!(
            removed,
            [
                "OPENAI_BASE_URL",
                "my_service_token",
                "AWS_SECRET_ACCESS_KEY",
                "GH_TOKEN"
            ]
        );
        let none = ShellEnvGuard::with_strict(vec![], || false);
        assert_eq!(removed_by(&none, &["ZAI_API_KEY"]), ["ZAI_API_KEY"]);
    }

    #[test]
    fn a_strict_scrub_drops_the_login_shell() {
        let spec = shell_spec("true", Path::new("/"));
        assert_eq!(spec.args[0], "-lc");
        let strict = ShellEnvGuard::with_strict(vec![], || true);
        let strict = strict.scrub(spec.clone(), std::iter::empty());
        assert_eq!(strict.args[0], "-c");
        let loose = ShellEnvGuard::with_strict(vec![], || false);
        assert_eq!(loose.scrub(spec, std::iter::empty()).args[0], "-lc");
    }

    #[tokio::test]
    async fn the_environment_policy_sets_and_removes() {
        let mut spec = shell_spec("echo \"[$KEPT][$GONE]\"", &dir());
        spec.env.set("KEPT", "yes");
        spec.env.set("GONE", "no");
        spec.env.remove.push(OsString::from("GONE"));
        // A name in `set` wins over the same name in `remove`.
        let capture = completed(&Exec::local(), spec).await;
        assert_eq!(capture.stdout.text(), "[yes][no]");

        let mut spec = shell_spec("echo \"[$HOME]\"", &dir());
        spec.env.remove.push(OsString::from("HOME"));
        let capture = completed(&Exec::local(), spec).await;
        assert_eq!(capture.stdout.text(), "[]");
    }

    #[tokio::test]
    async fn stdin_bytes_are_written_then_closed() {
        let spec = ProcessSpec::new("cat", dir(), ExecPurpose::Hook)
            .stdin(StdinSpec::Bytes(b"payload".to_vec()))
            .timeout(Duration::from_secs(10));
        let capture = completed(&Exec::local(), spec).await;
        assert_eq!(capture.stdout.text(), "payload");
    }

    #[tokio::test]
    async fn null_stdin_is_end_of_file() {
        let spec =
            ProcessSpec::new("cat", dir(), ExecPurpose::Helper).timeout(Duration::from_secs(10));
        let capture = completed(&Exec::local(), spec).await;
        assert_eq!(capture.stdout.text(), "");
    }

    #[tokio::test]
    async fn read_capped_drops_excess() {
        let data = vec![b'x'; 10_000];
        let mut reader = &data[..];
        let mut out = Stream {
            cap: 4096,
            ..Stream::default()
        };
        read_capped(&mut reader, &mut out, None).await.unwrap();
        assert!(out.truncated);
        assert_eq!(out.bytes.len(), 4096);
        assert!(
            out.text()
                .ends_with("<output truncated: exceeded 4096-byte cap>")
        );
    }

    #[tokio::test]
    async fn the_cap_belongs_to_the_spec() {
        let spec = shell_spec("head -c 5000 /dev/zero | tr '\\0' x", &dir()).max_output_bytes(100);
        let capture = completed(&Exec::local(), spec).await;
        assert_eq!(capture.stdout.bytes.len(), 100);
        assert!(capture.stdout.truncated);
    }

    /// A process that is only pipes: it wrote `early` and lives until its
    /// group gets SIGKILL, when its pipes close and it ends.
    struct Hung {
        stdout: Option<tokio::io::DuplexStream>,
        control: Arc<HungControl>,
        ended: tokio::sync::watch::Receiver<bool>,
    }

    struct HungControl {
        pipe: Mutex<Option<tokio::io::DuplexStream>>,
        end: tokio::sync::watch::Sender<bool>,
    }

    impl ProcessControl for HungControl {
        fn signal(&self, signal: Signal) {
            if signal == Signal::Kill {
                self.pipe.lock().unwrap().take();
                self.end.send_replace(true);
            }
        }

        fn group_alive(&self) -> bool {
            self.pipe.lock().unwrap().is_some()
        }
    }

    #[async_trait]
    impl ProcessHandle for Hung {
        fn pid(&self) -> Option<u32> {
            None
        }

        fn control(&self) -> Arc<dyn ProcessControl> {
            self.control.clone()
        }

        fn take_stdin(&mut self) -> Option<BoxWrite> {
            None
        }

        fn take_stdout(&mut self) -> Option<BoxRead> {
            self.stdout.take().map(|pipe| Box::new(pipe) as BoxRead)
        }

        fn take_stderr(&mut self) -> Option<BoxRead> {
            None
        }

        async fn wait(&mut self) -> std::io::Result<ExitStatus> {
            let _ = self.ended.wait_for(|ended| *ended).await;
            Ok(std::os::unix::process::ExitStatusExt::from_raw(9))
        }

        fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
            Ok(None)
        }
    }

    struct HungBackend;

    #[async_trait]
    impl ExecBackend for HungBackend {
        async fn spawn(&self, _spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, ExecError> {
            let (mut writer, reader) = tokio::io::duplex(64);
            writer.write_all(b"early").await.expect("room for it");
            let (end, ended) = tokio::sync::watch::channel(false);
            Ok(Box::new(Hung {
                stdout: Some(reader),
                control: Arc::new(HungControl {
                    pipe: Mutex::new(Some(writer)),
                    end,
                }),
                ended,
            }))
        }
    }

    /// What a command wrote before its timeout fired is kept. The timeout is
    /// time, so it runs on the virtual clock: it fires once the output is in
    /// and nothing else can happen, whatever the machine is doing.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_keeps_the_output() {
        let spec =
            ProcessSpec::new("hung", dir(), ExecPurpose::Helper).timeout(Duration::from_secs(5));
        let outcome = Exec::with_backend(Arc::new(HungBackend))
            .capture(spec, None)
            .await
            .expect("runs");
        let ExecOutcome::TimedOut(partial) = outcome else {
            panic!("expected a timeout, got {outcome:?}");
        };
        assert_eq!(partial.stdout.text(), "early");
    }

    /// Hands out the control of every process the local backend starts.
    struct Spy {
        controls: Mutex<Vec<Arc<dyn ProcessControl>>>,
    }

    #[async_trait]
    impl ExecBackend for Spy {
        async fn spawn(&self, spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, ExecError> {
            let handle = LocalBackend.spawn(spec).await?;
            self.controls.lock().unwrap().push(handle.control());
            Ok(handle)
        }
    }

    /// The timeout kills the command and what it started. The command prints
    /// nothing, so how soon the shell starts does not matter: the group exists
    /// from the moment it is spawned and a kill ends the run either way.
    #[tokio::test]
    async fn a_timeout_kills_the_group() {
        let spy = Arc::new(Spy {
            controls: Mutex::new(Vec::new()),
        });
        let spec = shell_spec("sleep 30 & sleep 30", &dir()).timeout(Duration::from_millis(200));
        let outcome = Exec::with_backend(spy.clone())
            .capture(spec, None)
            .await
            .expect("runs");
        assert!(matches!(outcome, ExecOutcome::TimedOut(_)), "{outcome:?}");
        let control = spy.controls.lock().unwrap().remove(0);
        // A killed leader stays in the group until it is reaped, which the
        // run's own wait does a moment after the kill.
        tokio::time::timeout(rb_testing::HANG_LIMIT, async {
            while control.group_alive() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the group outlived its timeout");
    }

    #[tokio::test]
    async fn a_handle_can_be_signalled_from_elsewhere() {
        let mut handle = Exec::local()
            .spawn(shell_spec("sleep 30", &dir()))
            .await
            .expect("spawn");
        let control = handle.control();
        assert!(control.group_alive());
        control.signal(Signal::Term);
        let status = tokio::time::timeout(Duration::from_secs(5), handle.wait())
            .await
            .expect("ends")
            .expect("waits");
        assert!(!status.success());
        assert!(handle.try_wait().expect("polls").is_some());
    }
}
