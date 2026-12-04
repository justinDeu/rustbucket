//! A stdio server's process: started through the host's `Exec` (a process
//! group of its own, killed with the daemon), its stderr kept in a ring
//! buffer.
//!
//! `npx` and `uvx` start the real server as a grandchild. Signalling the
//! group, not the pid, is what stops it.

use rb_tools::exec::{
    BoxRead, BoxWrite, Exec, ExecError, ProcessControl, ProcessHandle, ProcessSpec, Signal,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

/// How much of a server's stderr is kept.
pub const STDERR_KEPT_BYTES: usize = 64 * 1024;

/// How long a server has to exit after its stdin closes, before SIGTERM.
const EXIT_GRACE: Duration = Duration::from_secs(3);

/// How long SIGTERM has before SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(1);

/// The last [`STDERR_KEPT_BYTES`] a server wrote to stderr. The spec says
/// stderr is logging, so it is never read as a failure. It is shown when the
/// server fails.
#[derive(Debug, Default)]
pub struct StderrTail {
    text: Mutex<String>,
}

impl StderrTail {
    pub fn push_line(&self, line: &str) {
        let mut text = self.text.lock().unwrap_or_else(|e| e.into_inner());
        text.push_str(line);
        text.push('\n');
        if text.len() > STDERR_KEPT_BYTES {
            let mut cut = text.len() - STDERR_KEPT_BYTES;
            while !text.is_char_boundary(cut) {
                cut += 1;
            }
            text.drain(..cut);
        }
    }

    /// The last `lines` lines, or `None` when nothing was written.
    pub fn last_lines(&self, lines: usize) -> Option<String> {
        let text = self.text.lock().unwrap_or_else(|e| e.into_inner());
        let trimmed = text.trim_end();
        if trimmed.is_empty() {
            return None;
        }
        let all: Vec<&str> = trimmed.lines().collect();
        Some(all[all.len().saturating_sub(lines)..].join("\n"))
    }
}

/// A running server process. Dropping it kills the process group.
pub struct ServerProcess {
    pid: i32,
    control: Arc<dyn ProcessControl>,
    handle: tokio::sync::Mutex<Option<Box<dyn ProcessHandle>>>,
    /// Turns true when the task that reads the server's stderr reached the
    /// end of the pipe, so everything the server wrote is in the tail.
    stderr_done: tokio::sync::watch::Receiver<bool>,
}

impl std::fmt::Debug for ServerProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerProcess")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

/// The pipes of a started server.
pub struct Started {
    pub stdout: BoxRead,
    pub stdin: BoxWrite,
    pub process: Arc<ServerProcess>,
}

impl ServerProcess {
    /// Start `spec` through `exec`. Its stderr lines go to `stderr`.
    pub async fn spawn(
        exec: &Exec,
        spec: ProcessSpec,
        stderr: Arc<StderrTail>,
    ) -> Result<Started, ExecError> {
        let program = spec.program.to_string_lossy().into_owned();
        let mut handle = exec.spawn(spec).await?;
        let pid = handle.pid().map(|id| id as i32).unwrap_or(0);
        let control = handle.control();
        let (Some(stdout), Some(stdin)) = (handle.take_stdout(), handle.take_stdin()) else {
            control.signal(Signal::Kill);
            return Err(ExecError::Process(format!(
                "{program} started without its input and output pipes"
            )));
        };
        let (done, stderr_done) = tokio::sync::watch::channel(false);
        match handle.take_stderr() {
            Some(err) => {
                tokio::spawn(async move {
                    let mut lines = BufReader::new(err).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        // Only the owning server can redact expanded credentials.
                        // Keep stderr for its scrubbed status, not the daemon log.
                        stderr.push_line(&line);
                    }
                    let _ = done.send(true);
                });
            }
            None => {
                let _ = done.send(true);
            }
        }
        Ok(Started {
            stdout,
            stdin,
            process: Arc::new(ServerProcess {
                pid,
                control,
                handle: tokio::sync::Mutex::new(Some(handle)),
                stderr_done,
            }),
        })
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// How the process ended, once it has. `None` while it runs.
    pub async fn exit_status(&self) -> Option<std::process::ExitStatus> {
        let mut handle = self.handle.lock().await;
        handle.as_mut()?.try_wait().ok().flatten()
    }

    /// Wait up to `limit` for the process to end on its own.
    pub async fn wait_exit(&self, limit: Duration) -> Option<std::process::ExitStatus> {
        let mut handle = self.handle.lock().await;
        let handle = handle.as_mut()?;
        tokio::time::timeout(limit, handle.wait())
            .await
            .ok()
            .and_then(Result::ok)
    }

    /// Wait up to `limit` for the process to end and for its stderr to reach
    /// the end of the pipe. A server whose connection closed has written what
    /// explains why (`fatal: ...`) just before it ended, and the task that
    /// reads stderr may not have stored it yet: asking for the tail first
    /// loses the line. Returns how the process ended, if it did. The limit
    /// matters only when the process outlives its connection or a descendant
    /// holds the pipe.
    pub async fn settle(&self, limit: Duration) -> Option<std::process::ExitStatus> {
        let mut done = self.stderr_done.clone();
        let (status, _) = tokio::join!(self.wait_exit(limit), async {
            let _ = tokio::time::timeout(limit, done.wait_for(|done| *done)).await;
        });
        status
    }

    /// Stop the server: its stdin is already closed by the caller. Wait a
    /// moment for it to exit, then SIGTERM the group, then SIGKILL it. The
    /// group is killed in the end in any case, for grandchildren the server
    /// left behind.
    pub async fn shutdown(&self) {
        if self.wait_exit(EXIT_GRACE).await.is_none() {
            self.control.signal(Signal::Term);
            if self.wait_exit(TERM_GRACE).await.is_none() {
                self.control.signal(Signal::Kill);
                self.wait_exit(TERM_GRACE).await;
            }
        }
        self.control.signal(Signal::Kill);
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        self.control.signal(Signal::Kill);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_tools::exec::{ExecPurpose, StdinSpec};
    use std::path::Path;

    /// A server that exits at once and leaves a descendant that writes its
    /// last words to stderr a moment later, after the leader is gone. Settling
    /// waits for the end of the pipe, not just for the exit.
    #[tokio::test]
    async fn settling_keeps_what_stderr_gets_after_the_exit() {
        let tail = Arc::new(StderrTail::default());
        let spec = ProcessSpec::new("sh", Path::new("/"), ExecPurpose::McpServer)
            .args([
                "-c",
                "( exec >&-; sleep 0.3; echo fatal: asked to exit >&2 ) & exec >&-; exit 7",
            ])
            .stdin(StdinSpec::Piped);
        let started = ServerProcess::spawn(&Exec::local(), spec, tail.clone())
            .await
            .expect("starts");

        let status = started.process.settle(Duration::from_secs(30)).await;

        assert_eq!(status.and_then(|s| s.code()), Some(7));
        assert_eq!(tail.last_lines(5).as_deref(), Some("fatal: asked to exit"));
    }

    #[test]
    fn the_tail_keeps_the_newest_lines_within_the_limit() {
        let tail = StderrTail::default();
        assert_eq!(tail.last_lines(3), None);
        for i in 0..10_000 {
            tail.push_line(&format!("line {i}"));
        }
        let last = tail.last_lines(2).unwrap();
        assert_eq!(last, "line 9998\nline 9999");
        assert!(tail.text.lock().unwrap().len() <= STDERR_KEPT_BYTES);
    }
}
