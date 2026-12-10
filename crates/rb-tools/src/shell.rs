use crate::exec::{Exec, ExecOutcome, Partial, Run, RunOptions, shell_spec};
use crate::jobs::{Adopt, JobManager};
use crate::limits::{DEFAULT_TIMEOUT_SECS, MAX_TIMEOUT_SECS};
use crate::live_output::LiveOutput;
use crate::scope;
use crate::{
    Concurrency, PermissionParamSpec, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput,
    ToolPermissionSpec,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use rb_schema::job::JobInfo;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Resolve the effective `timeout_secs` from tool args: the model-supplied
/// value when present, the default otherwise, clamped to `MAX_TIMEOUT_SECS`
/// so an oversized request can never effectively disable the timeout.
fn resolve_timeout_secs(args: &serde_json::Value) -> u64 {
    args.get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .min(MAX_TIMEOUT_SECS)
}

/// The directory a call runs in: the session's working directory, or the
/// `workdir` argument, which must be an existing directory inside the working
/// directory or a workspace root. The shell itself is not confined (`cd`
/// reaches anywhere), but a directory the model names outright is a claim
/// about where it works, and the user decides what the workspace is.
pub(crate) fn resolve_workdir(args: &serde_json::Value, ctx: &ToolContext) -> Result<PathBuf> {
    let Some(raw) = args
        .get("workdir")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    else {
        return Ok(ctx.cwd.clone());
    };
    let dir = scope::resolve_existing(raw, &ctx.cwd, ctx.roots.read_roots())
        .map_err(|e| anyhow!("workdir: {e}"))?;
    if !dir.is_dir() {
        return Err(anyhow!("workdir is not a directory: {}", dir.display()));
    }
    Ok(dir)
}

/// A line that opens with `cd <dir> && rest`, in a call with no `workdir`, runs
/// `rest` with the process started in `<dir>`. The permission engine judged
/// the line where that `cd` leads (`build_permission_request`); a shell that
/// ran the `cd` itself could go elsewhere, because a `CDPATH` the login
/// profile sets re-roots a bare name. So the directory is resolved here, once,
/// and the shell never sees the `cd`. A directory that does not exist leaves
/// the line whole: the shell reports the failed `cd`.
pub(crate) fn run_where_it_was_judged(
    command: &str,
    args: &serde_json::Value,
    cwd: PathBuf,
) -> (String, PathBuf) {
    let has_workdir = args
        .get("workdir")
        .and_then(|v| v.as_str())
        .is_some_and(|raw| !raw.trim().is_empty());
    if !has_workdir
        && let Some((dir, rest)) = crate::permissions::shell::split_leading_cd(command)
        && let Some(target) = std::fs::canonicalize(scope::absolute(&dir, &cwd))
            .ok()
            .filter(|target| target.is_dir())
    {
        return (rest, target);
    }
    (command.to_string(), cwd)
}

/// The `stdout:` / `stderr:` body shared by finished and stopped runs.
fn render_streams(stdout: &str, stderr: &str) -> String {
    format!(
        "stdout:\n{}\n\nstderr:\n{}",
        if stdout.is_empty() { "<empty>" } else { stdout },
        if stderr.is_empty() { "<empty>" } else { stderr },
    )
}

/// Executes arbitrary shell commands via `sh -lc` in the session cwd.
///
/// Unlike the file tools (`read_file`/`edit_file`/`write_file`, which confine
/// paths to the working directory via `resolve_within_cwd`), `shell` is
/// intentionally NOT path-confined. It runs whatever command it is given.
/// Static path-checking of a shell command is unreliable — `cd .. && cat x`,
/// `cat $(printf ../x)`, symlinks, and redirection all defeat it — so a real
/// boundary would require OS-level sandboxing, not string inspection.
/// Out-of-workspace access is therefore governed by the permission/approval
/// layer (`ToolPermissionSpec` below), not by path validation.
pub struct ShellTool {
    descriptor: ToolDescriptor,
}

/// Render a process exit status as the `status: …` line of the tool output.
///
/// `ExitStatus::code()` returns `None` when the process was killed by a
/// signal (OOM kill, external `SIGKILL`, …). The previous implementation
/// turned that `None` into `0` via `unwrap_or_default()`, masking a signal
/// death as a clean success so the model could not tell a command had died.
/// Instead we map a signal death to a clearly non-zero status (`-1`) and, on
/// Unix, surface the signal number via
/// [`std::os::unix::process::ExitStatusExt::signal`].
fn status_line(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("status: {code}"),
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                match status.signal() {
                    Some(sig) => format!("status: -1 (killed by signal {sig})"),
                    None => "status: -1 (terminated by signal)".to_string(),
                }
            }
            #[cfg(not(unix))]
            {
                "status: -1".to_string()
            }
        }
    }
}

/// Line that starts the note on a command that went on as a background job,
/// after the usual `stdout:` and `stderr:` sections. The transcript renderer
/// (`renderers/tools.lua`) shows what follows it apart from the output. Keep
/// the two in sync.
pub(crate) const JOB_NOTE_MARKER: &str = "@@job@@";

/// The tool result for a command whose shell exited and left processes
/// running: the usual result, then a note.
fn render_detached(detached: &DetachedShell) -> String {
    let job = &detached.job;
    format!(
        "{}\n{}\n\n{JOB_NOTE_MARKER}\nThe command exited, but processes it started are \
         still running. They continue as background job {} (log: {}). You are told when it \
         ends, so do not poll. Read output so far with job_output, stop it with job_kill.",
        status_line(&detached.exit),
        render_streams(
            &detached.partial.stdout.text(),
            &detached.partial.stderr.text(),
        ),
        job.id,
        job.log_path
    )
}

impl ShellTool {
    pub fn new() -> Self {
        let descriptor = ToolDescriptor {
            name: "shell".to_string(),
            description: "Run a command with `sh -lc` and return stdout, stderr and the exit \
                status. No terminal, pager or editor. Killed at the timeout. Processes \
                left running (a trailing `&`) become a background job, and you are told \
                when it ends. `run_in_background` starts a server, watcher or long build \
                detached."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Default 60, max 300"
                    },
                    "run_in_background": {
                        "type": "boolean"
                    },
                    "workdir": {
                        "type": "string",
                        "description": "A workspace directory to run in, in place of cd"
                    }
                },
                "required": ["command"]
            }),
            category: ToolCategory::Execute,
            permission: ToolPermissionSpec {
                category: ToolCategory::Execute,
                params: vec![
                    PermissionParamSpec::ShellCommand {
                        name: "command".to_string(),
                    },
                    PermissionParamSpec::ShellWorkdir {
                        name: "workdir".to_string(),
                    },
                ],
            },
            concurrency: Concurrency::Exclusive,
        };
        Self { descriptor }
    }
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new()
    }
}

/// A foreground command whose shell exited and left processes behind, which
/// now run as a background job.
pub(crate) struct DetachedShell {
    pub job: JobInfo,
    /// The shell's own exit status.
    pub exit: ExitStatus,
    /// What the command had written when it was handed over.
    pub partial: Partial,
}

/// Where the processes a foreground command leaves behind may go instead of
/// being killed. Given only to a run that can have jobs. A command that
/// outlives its timeout is killed either way: the timeout is what bounds a
/// hung command.
pub(crate) struct Detach<'a> {
    pub jobs: &'a JobManager,
    pub session_id: &'a str,
    pub log_dir: &'a Path,
}

/// How [`run_shell`] ended.
pub(crate) enum ShellRun {
    Finished(ExecOutcome),
    Detached(Box<DetachedShell>),
}

/// Run `command` under `sh -lc` in `cwd`, through `exec`, with the shell's
/// output capped and `timeout_secs` enforced. Every byte also goes to `live`
/// as it arrives, and a shell that exits leaving processes running goes on as
/// a job through `detach` instead of being killed. What a finished run
/// returns is the same capped capture either way: live output is for the
/// person watching, not the model.
pub(crate) async fn run_shell(
    exec: &Exec,
    command: &str,
    cwd: &Path,
    timeout_secs: u64,
    cancel: Option<&CancellationToken>,
    live: Option<&LiveOutput>,
    detach: Option<&Detach<'_>>,
) -> Result<ShellRun> {
    let spec = shell_spec(command, cwd).timeout(Duration::from_secs(timeout_secs));
    let run = exec
        .run(
            spec,
            RunOptions {
                cancel,
                live,
                linger: detach.is_some(),
            },
        )
        .await?;
    let lingering = match run {
        Run::Finished(outcome) => return Ok(ShellRun::Finished(outcome)),
        Run::Lingering(lingering) => *lingering,
    };
    // Only a run given a `Detach` can end this way.
    let detach = detach.ok_or_else(|| anyhow!("a shell run detached without a place to go"))?;

    // The readers of the run are gone. The pipes are ours again to hand over.
    let partial = lingering.partial;
    let mut head = partial.stdout.bytes.clone();
    if !partial.stderr.bytes.is_empty() {
        if !head.is_empty() && !head.ends_with(b"\n") {
            head.push(b'\n');
        }
        head.extend_from_slice(b"--- stderr ---\n");
        head.extend_from_slice(&partial.stderr.bytes);
    }
    let exit = lingering.exit;
    let adopted = detach.jobs.adopt(Adopt {
        session_id: detach.session_id,
        command,
        cwd,
        log_dir: detach.log_dir,
        handle: lingering.handle,
        stdout: Some(lingering.stdout),
        stderr: Some(lingering.stderr),
        already_written: &head,
    });
    Ok(match adopted {
        Ok(job) => ShellRun::Detached(Box::new(DetachedShell { job, exit, partial })),
        // No room for a job: `adopt` stopped the processes. The command ends
        // as it would have without the option.
        Err(limit) => {
            let note = format!("processes the command left running were stopped: {limit}");
            let mut partial = partial;
            let stderr = append_note(partial.stderr.text(), &note);
            partial.stderr.bytes = stderr.into_bytes();
            partial.stderr.truncated = false;
            ShellRun::Finished(ExecOutcome::Completed(crate::exec::Capture {
                exit,
                stdout: partial.stdout,
                stderr: partial.stderr,
            }))
        }
    })
}

fn append_note(mut text: String, note: &str) -> String {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(note);
    text
}

#[async_trait]
impl Tool for ShellTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        self.execute(args, ctx).await.into()
    }
}

impl ShellTool {
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("shell tool requires {{\"command\": \"...\"}}"))?;

        if command.trim().is_empty() {
            return Err(anyhow!("shell command cannot be empty"));
        }

        let cwd = resolve_workdir(&args, ctx)?;
        let (command, cwd) = run_where_it_was_judged(command, &args, cwd);
        let command = command.as_str();

        // The permission engine saw this call as an ordinary shell command:
        // the flag is not part of the facts it judges. It only decides who
        // owns the process.
        if args
            .get("run_in_background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return crate::jobs::start_background(command, &cwd, ctx).await;
        }

        let timeout_secs = resolve_timeout_secs(&args);

        let truncated_cmd: String = if command.chars().count() > 60 {
            command.chars().take(60).chain(['…']).collect()
        } else {
            command.to_string()
        };

        // A stopped run is an error result, but it carries the output the
        // command produced before it was killed: that is often the only
        // evidence of what a hung or abandoned command was doing.
        //
        // Live output goes to whoever watches, coalesced. The guard stops the
        // feed when this call ends, so no delta follows the result.
        let live = ctx.progress.clone().map(LiveOutput::start);
        // A run that can have jobs keeps the processes a command leaves behind
        // as one instead of killing them.
        let detach = ctx
            .state
            .get::<crate::jobs::JobsHandle>()
            .map(|handle| Detach {
                jobs: &handle.jobs,
                session_id: &ctx.session_id,
                log_dir: &handle.log_dir,
            });
        let outcome = run_shell(
            &ctx.exec,
            command,
            &cwd,
            timeout_secs,
            ctx.cancel.as_ref(),
            live.as_ref(),
            detach.as_ref(),
        )
        .await;
        drop(live);
        let outcome = match outcome? {
            ShellRun::Finished(outcome) => outcome,
            ShellRun::Detached(detached) => {
                return Ok(render_detached(&detached));
            }
        };
        let capture = match outcome {
            ExecOutcome::Completed(capture) => capture,
            ExecOutcome::TimedOut(partial) => {
                return Err(anyhow!(
                    "shell command timed out after {timeout_secs}s: {truncated_cmd}\n\
                     The command was killed. If it is meant to keep running, start it again \
                     with run_in_background.\n\
                     Output up to that point:\n{}",
                    render_streams(&partial.stdout.text(), &partial.stderr.text())
                ));
            }
            ExecOutcome::Cancelled(partial) => {
                return Err(anyhow!(
                    "shell command interrupted: {truncated_cmd}\n\
                     The turn was cancelled and the command was killed before it finished. \
                     Output up to that point:\n{}",
                    render_streams(&partial.stdout.text(), &partial.stderr.text())
                ));
            }
        };

        Ok(format!(
            "{}\n{}",
            status_line(&capture.exit),
            render_streams(&capture.stdout.text(), &capture.stderr.text())
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rb_testing::TestDir;

    /// Every argument the shell tool takes is either something the permission
    /// engine sees or something that provably cannot change what runs. An
    /// argument that changes where or how a command runs and that the engine
    /// never sees is a hole in plan mode (`workdir` was one). Adding an
    /// argument fails this test until someone decides which kind it is.
    #[test]
    fn every_argument_is_a_permission_fact_or_known_not_to_matter() {
        // `timeout_secs` bounds the run. `run_in_background` decides who owns
        // the process, not what it does.
        const NOT_FACTS: [&str; 2] = ["timeout_secs", "run_in_background"];
        let tool = ShellTool::new();
        let descriptor = tool.descriptor();
        let declared: Vec<&str> = descriptor
            .permission
            .params
            .iter()
            .filter_map(|param| match param {
                PermissionParamSpec::ShellCommand { name }
                | PermissionParamSpec::ShellWorkdir { name } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        let properties = descriptor.input_schema["properties"].as_object().unwrap();
        for name in properties.keys() {
            assert!(
                declared.contains(&name.as_str()) || NOT_FACTS.contains(&name.as_str()),
                "the shell argument {name:?} is invisible to the permission engine"
            );
        }
        assert!(declared.contains(&"command") && declared.contains(&"workdir"));
    }
    use crate::limits::MAX_STREAM_BYTES;
    use serde_json::json;

    #[test]
    fn resolve_timeout_secs_defaults_passes_a_value_and_clamps_to_the_cap() {
        assert_eq!(resolve_timeout_secs(&json!({})), DEFAULT_TIMEOUT_SECS);
        assert_eq!(resolve_timeout_secs(&json!({ "timeout_secs": 42 })), 42);
        assert_eq!(
            resolve_timeout_secs(&json!({ "timeout_secs": MAX_TIMEOUT_SECS })),
            MAX_TIMEOUT_SECS
        );
        // A model-supplied value far above the cap must be clamped down so a
        // runaway value can't effectively disable the timeout.
        assert_eq!(
            resolve_timeout_secs(&json!({ "timeout_secs": u64::MAX })),
            MAX_TIMEOUT_SECS
        );
    }

    #[tokio::test]
    async fn run_clamps_oversized_timeout_and_still_completes() {
        // An oversized timeout must be clamped, not rejected: a quick command
        // returns normally instead of erroring or waiting u64::MAX seconds.
        let tool = ShellTool::new();
        let cwd = TestDir::new();
        let result = tool
            .run(
                json!({ "command": "true", "timeout_secs": u64::MAX }),
                &ToolContext::new(&cwd),
            )
            .await
            .into_result()
            .expect("quick command should complete under a clamped timeout");
        assert!(result.contains("status: 0"));
    }

    // Regression: when the child is killed by a signal (OOM, external
    // SIGKILL, …), `ExitStatus::code()` returns `None`. The old code mapped
    // that `None` to `0` via `unwrap_or_default()`, so the model saw a clean
    // success. The reported status must instead be clearly non-zero, and on
    // Unix the signal number must be surfaced.
    #[tokio::test]
    async fn signal_termination_reports_nonzero_status() {
        let tool = ShellTool::new();
        let dir = TestDir::new();

        // `kill -9 $$` makes the shell terminate itself with SIGKILL, which
        // cannot be trapped or converted into an exit code.
        let out = tool
            .run(json!({ "command": "kill -9 $$" }), &ToolContext::new(&dir))
            .await
            .into_result()
            .expect("shell tool must still return output for a signal death");

        assert!(
            !out.contains("status: 0"),
            "signal death must not be masked as status 0; got: {out}"
        );
        assert!(
            out.contains("status: -1"),
            "expected status -1 for signal death; got: {out}"
        );
        assert!(
            out.contains("signal 9"),
            "expected signal number 9 (SIGKILL) in output; got: {out}"
        );
    }

    // Sanity check: a command that exits normally still reports its real
    // exit code, so the fix does not regress the success / explicit-failure
    // paths.
    #[tokio::test]
    async fn normal_exit_reports_real_code() {
        let tool = ShellTool::new();
        let dir = TestDir::new();

        let out = tool
            .run(json!({ "command": "exit 42" }), &ToolContext::new(&dir))
            .await
            .into_result()
            .expect("shell tool must run");
        assert!(
            out.contains("status: 42"),
            "normal exit code must be reported verbatim; got: {out}"
        );
    }

    /// Returns true if a process with `pid` still exists (`kill(pid, 0)`
    /// succeeds or fails with `EPERM` — the latter still means it's alive).
    fn pid_alive(pid: i32) -> bool {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        // EPERM => process exists but we may not signal it (still alive).
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    // Regression: on timeout, `kill_on_drop` only SIGKILLs the `sh` process,
    // leaving grandchildren (the real command and its descendants) running.
    // With the process-group fix, the whole group is killed, so a grandchild
    // spawned by the command must be dead after the timeout fires.
    #[tokio::test]
    async fn timeout_kills_grandchildren() {
        let dir = TestDir::new();
        let pidfile = dir.join("pgroup.pid");
        let pidfile_str = pidfile.to_str().expect("utf8 path");

        // The outer `sh -lc` launches a grandchild (`sh -c ...`) that records
        // its own PID and then sleeps; the parent also blocks. A short timeout
        // forces the kill path.
        let command = format!("sh -c 'echo $$ > {pidfile_str}; sleep 30' & sleep 30");

        let tool = ShellTool::new();
        let err = tool
            .run(
                json!({ "command": command, "timeout_secs": 1 }),
                &ToolContext::new(&dir),
            )
            .await
            .into_result()
            .expect_err("command must time out");
        assert!(err.to_string().contains("timed out"), "got: {err}");

        // Read the grandchild PID (written promptly after spawn).
        let mut grandchild_pid = None;
        for _ in 0..50 {
            if let Ok(contents) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = contents.trim().parse::<i32>()
            {
                grandchild_pid = Some(pid);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let grandchild_pid = grandchild_pid.expect("grandchild should have recorded its PID");

        // The SIGKILL is delivered asynchronously; poll until the grandchild
        // is gone (it should be, well before its own `sleep 30` would end).
        let mut dead = false;
        for _ in 0..100 {
            if !pid_alive(grandchild_pid) {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let _ = std::fs::remove_file(&pidfile);
        // Best-effort cleanup in case the fix regressed and the grandchild
        // is still alive (so the test doesn't leak a 30s sleeper).
        if !dead {
            unsafe {
                libc::kill(grandchild_pid as libc::pid_t, libc::SIGKILL);
            }
        }

        assert!(
            dead,
            "grandchild PID {grandchild_pid} should be dead after timeout-kill"
        );
    }

    #[tokio::test]
    async fn test_high_volume_output_is_truncated_not_buffered() {
        // Emit well over the per-stream cap, then exit. Before the fix this
        // buffered every byte (OOM risk for unbounded producers); now it is
        // capped and clearly marked as truncated.
        let bytes = MAX_STREAM_BYTES + 1_000_000;
        let tool = ShellTool::new();
        let result = tool
            .run(
                json!({ "command": format!("head -c {bytes} /dev/zero") }),
                &ToolContext::new(Path::new(".")),
            )
            .await
            .into_result()
            .expect("shell command should succeed");

        assert!(
            result.contains("<output truncated"),
            "expected truncation marker, got {} bytes of output",
            result.len()
        );
        // Captured output must stay near the cap, not the full emitted volume.
        assert!(
            result.len() < MAX_STREAM_BYTES + 4096,
            "captured output {} bytes exceeded cap {}",
            result.len(),
            MAX_STREAM_BYTES
        );
    }

    #[tokio::test]
    async fn test_small_output_not_marked_truncated() {
        let tool = ShellTool::new();
        let result = tool
            .run(
                json!({ "command": "printf hello" }),
                &ToolContext::new(Path::new(".")),
            )
            .await
            .into_result()
            .expect("shell command should succeed");

        assert!(result.contains("hello"));
        assert!(!result.contains("<output truncated"));
    }

    /// Poll until `path` exists, so a test acts only once the command it
    /// started has reached a known point.
    async fn wait_for_file(path: &Path) {
        for _ in 0..500 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} never appeared", path.display());
    }

    // Regression: the shell tool passed no cancel token, so a cancelled turn
    // waited for the command to exit or time out. Cancel must kill the whole
    // process group promptly and still hand back the output so far.
    #[tokio::test]
    async fn cancel_kills_the_process_group_and_returns_partial_output() {
        let dir = TestDir::new();
        let ready = dir.join("ready");
        let pidfile = dir.join("grandchild.pid");
        // A grandchild records its PID and sleeps; the parent prints a line
        // on each stream, waits for the PID file, signals readiness, then
        // blocks. Without the wait, `touch ready` can run before the
        // grandchild has written its PID, and the cancel kills it first.
        let command = format!(
            "sh -c 'echo $$ > {pid}; sleep 30' & echo out-before-cancel; \
             echo err-before-cancel >&2; \
             while [ ! -s {pid} ]; do sleep 0.02; done; touch {ready}; sleep 30",
            pid = pidfile.display(),
            ready = ready.display()
        );

        let token = CancellationToken::new();
        let canceller = token.clone();
        let ready_for_task = ready.clone();
        let cancel_task = tokio::spawn(async move {
            wait_for_file(&ready_for_task).await;
            canceller.cancel();
        });

        let tool = ShellTool::new();
        let ctx = ToolContext {
            cancel: Some(token.clone()),
            ..ToolContext::new(&dir)
        };
        let err = tool
            .run(json!({ "command": command, "timeout_secs": 30 }), &ctx)
            .await
            .into_result()
            .expect_err("a cancelled command is an error result");
        cancel_task.await.expect("cancel task");

        let text = err.to_string();
        assert!(text.contains("interrupted"), "must be marked: {text}");
        assert!(
            text.contains("out-before-cancel") && text.contains("err-before-cancel"),
            "output written before the cancel must be returned: {text}"
        );

        let grandchild_pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("grandchild recorded its PID")
            .trim()
            .parse()
            .expect("pid");
        let mut dead = false;
        for _ in 0..100 {
            if !pid_alive(grandchild_pid) {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !dead {
            unsafe {
                libc::kill(grandchild_pid as libc::pid_t, libc::SIGKILL);
            }
        }
        assert!(
            dead,
            "grandchild PID {grandchild_pid} should be dead after cancel"
        );
    }

    // A token that is already cancelled stops the command before it does
    // anything, rather than letting it run to its timeout.
    #[tokio::test]
    async fn already_cancelled_token_returns_at_once() {
        let token = CancellationToken::new();
        token.cancel();
        let dir = TestDir::new();
        let outcome = Exec::local()
            .capture(
                shell_spec("sleep 30", &dir).timeout(Duration::from_secs(30)),
                Some(&token),
            )
            .await
            .expect("spawn");
        assert!(matches!(outcome, ExecOutcome::Cancelled(_)));
    }

    // A timed-out command reports the output it produced before the kill.
    #[tokio::test]
    async fn timeout_returns_partial_output() {
        let tool = ShellTool::new();
        let dir = TestDir::new();
        let err = tool
            .run(
                json!({ "command": "echo before-timeout; sleep 30", "timeout_secs": 1 }),
                &ToolContext::new(&dir),
            )
            .await
            .into_result()
            .expect_err("command must time out");
        let text = err.to_string();
        assert!(text.contains("timed out"), "got: {text}");
        assert!(
            text.contains("before-timeout"),
            "output written before the timeout must be returned: {text}"
        );
    }

    // ---- workdir ----

    fn workdir_rig() -> (tempfile::TempDir, ToolContext, PathBuf, PathBuf) {
        let base = tempfile::tempdir().expect("tempdir");
        let base_path = base.path().canonicalize().expect("canonical");
        let cwd = base_path.join("work");
        let other = base_path.join("other");
        std::fs::create_dir_all(cwd.join("sub")).expect("sub");
        std::fs::create_dir_all(&other).expect("other");
        let ctx = ToolContext::new(&cwd);
        (base, ctx, cwd, other)
    }

    #[tokio::test]
    async fn a_leading_cd_is_resolved_here_and_the_shell_never_runs_it() {
        let (_base, ctx, cwd, _) = workdir_rig();
        // The shell gets the tail and starts in `sub`.
        let (tail, dir) = run_where_it_was_judged("cd sub && pwd", &json!({}), cwd.clone());
        assert_eq!((tail.as_str(), dir), ("pwd", cwd.join("sub")));
        let out = ShellTool::new()
            .run(json!({ "command": "cd sub && pwd" }), &ctx)
            .await
            .into_result()
            .expect("runs");
        assert!(
            out.contains(&cwd.join("sub").display().to_string()),
            "{out}"
        );
        // A directory that is not there fails the way `cd` does.
        let failed = ShellTool::new()
            .run(json!({ "command": "cd nope && pwd" }), &ctx)
            .await
            .into_result();
        assert!(failed.is_err() || !failed.unwrap().contains("work"));
        // A `workdir` keeps the line whole.
        let out = ShellTool::new()
            .run(json!({ "command": "cd .. && pwd", "workdir": "sub" }), &ctx)
            .await
            .into_result()
            .expect("runs");
        assert!(out.contains(&cwd.display().to_string()), "{out}");
    }

    #[tokio::test]
    async fn workdir_runs_the_command_in_a_directory_of_the_workspace() {
        let (_base, ctx, cwd, _) = workdir_rig();
        let out = ShellTool::new()
            .run(json!({ "command": "pwd", "workdir": "sub" }), &ctx)
            .await
            .into_result()
            .expect("runs");
        assert!(
            out.contains(&format!("{}", cwd.join("sub").display())),
            "{out}"
        );
        // Absolute paths inside the working directory work the same.
        let abs = cwd.join("sub");
        let out = ShellTool::new()
            .run(
                json!({ "command": "pwd", "workdir": abs.display().to_string() }),
                &ctx,
            )
            .await
            .into_result()
            .expect("runs");
        assert!(out.contains(&format!("{}", abs.display())), "{out}");
    }

    #[tokio::test]
    async fn workdir_may_name_a_workspace_root() {
        let (_base, mut ctx, _, other) = workdir_rig();
        ctx.roots = ctx.roots.with_extra(std::slice::from_ref(&other), &[]);
        let out = ShellTool::new()
            .run(
                json!({ "command": "pwd", "workdir": other.display().to_string() }),
                &ctx,
            )
            .await
            .into_result()
            .expect("a root is a place to work");
        assert!(out.contains(&format!("{}", other.display())), "{out}");
    }

    #[tokio::test]
    async fn workdir_outside_every_root_is_refused_and_nothing_runs() {
        let (_base, ctx, cwd, other) = workdir_rig();
        let marker = cwd.join("ran");
        let err = ShellTool::new()
            .run(
                json!({
                    "command": format!("touch {}", marker.display()),
                    "workdir": other.display().to_string()
                }),
                &ctx,
            )
            .await
            .into_result()
            .expect_err("outside the workspace");
        let text = err.to_string();
        assert!(text.contains("outside the workspace"), "{text}");
        assert!(text.contains("/add-dir"), "{text}");
        assert!(!marker.exists());
        // A symlink inside the working directory does not lead out either.
        std::os::unix::fs::symlink(&other, cwd.join("link")).expect("link");
        let err = ShellTool::new()
            .run(json!({ "command": "pwd", "workdir": "link" }), &ctx)
            .await
            .into_result()
            .expect_err("a link out is outside");
        assert!(err.to_string().contains("outside the workspace"), "{err}");
        // So does `..`.
        let err = ShellTool::new()
            .run(json!({ "command": "pwd", "workdir": ".." }), &ctx)
            .await
            .into_result()
            .expect_err("above the working directory");
        assert!(err.to_string().contains("outside the workspace"), "{err}");
    }

    #[tokio::test]
    async fn workdir_must_be_an_existing_directory() {
        let (_base, ctx, cwd, _) = workdir_rig();
        std::fs::write(cwd.join("file.txt"), "x").expect("file");
        let missing = ShellTool::new()
            .run(json!({ "command": "pwd", "workdir": "nope" }), &ctx)
            .await
            .into_result()
            .expect_err("missing");
        assert!(missing.to_string().starts_with("workdir:"), "{missing}");
        let file = ShellTool::new()
            .run(json!({ "command": "pwd", "workdir": "file.txt" }), &ctx)
            .await
            .into_result()
            .expect_err("a file");
        assert!(file.to_string().contains("not a directory"), "{file}");
    }

    #[tokio::test]
    async fn a_blank_workdir_means_the_working_directory() {
        let (_base, ctx, cwd, _) = workdir_rig();
        let out = ShellTool::new()
            .run(json!({ "command": "pwd", "workdir": "  " }), &ctx)
            .await
            .into_result()
            .expect("runs");
        assert!(out.contains(&format!("{}", cwd.display())), "{out}");
    }

    #[tokio::test]
    async fn workdir_applies_to_a_background_job() {
        let rig = JobRig::new();
        std::fs::create_dir(rig.dir.path().join("sub")).expect("sub");
        let out = rig
            .run(json!({
                "command": "pwd > where.txt",
                "workdir": "sub",
                "run_in_background": true
            }))
            .await
            .expect("starts");
        let id = job_id_in(&out);
        rig.jobs
            .read_output("s1", &id, None, Duration::from_secs(10), None)
            .await
            .expect("reads");
        for _ in 0..100 {
            if rig.dir.path().join("sub/where.txt").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let written = std::fs::read_to_string(rig.dir.path().join("sub/where.txt"))
            .expect("the job ran in sub");
        assert!(written.trim_end().ends_with("sub"), "{written}");
    }

    // ---- the environment of every shell call ----

    #[tokio::test]
    async fn every_shell_call_runs_with_no_pager_or_editor() {
        let rig = JobRig::new();
        let out = ShellTool::new()
            .run(
                json!({ "command": "echo \"$PAGER|$GIT_PAGER|$GIT_EDITOR|$GIT_TERMINAL_PROMPT\"" }),
                &ToolContext::new(TestDir::new().path()),
            )
            .await
            .into_result()
            .expect("runs");
        assert!(out.contains("cat|cat|true|0"), "{out}");

        // A background job is a shell call too.
        let started = rig
            .run(json!({
                "command": "echo \"$PAGER|$GIT_PAGER|$GIT_EDITOR|$GIT_TERMINAL_PROMPT\"",
                "run_in_background": true
            }))
            .await
            .expect("starts");
        let id = job_id_in(&started);
        let done = rig
            .jobs
            .read_output("s1", &id, None, Duration::from_secs(10), None)
            .await
            .expect("reads");
        assert!(done.text.contains("cat|cat|true|0"), "{}", done.text);
    }

    // ---- keeping a foreground command as a job ----

    use crate::jobs::{JobManager, JobOptions, JobsHandle};
    use std::sync::Arc;

    struct JobRig {
        jobs: Arc<JobManager>,
        dir: tempfile::TempDir,
    }

    impl JobRig {
        fn new() -> Self {
            Self::with(JobOptions::default())
        }

        fn with(options: JobOptions) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let jobs = JobManager::with_options(options);
            Self { jobs, dir }
        }

        /// A call of session `s1`, which may start jobs.
        fn ctx(&self) -> ToolContext {
            let mut ctx = ToolContext {
                session_id: "s1".to_string(),
                ..ToolContext::new(self.dir.path())
            };
            ctx.state.insert(JobsHandle {
                jobs: self.jobs.clone(),
                log_dir: self.dir.path().join("jobs"),
            });
            ctx
        }

        async fn run(&self, args: serde_json::Value) -> Result<String> {
            ShellTool::new().run(args, &self.ctx()).await.into_result()
        }
    }

    fn job_id_in(text: &str) -> String {
        let after = text.split("background job ").nth(1).expect("a job id");
        after
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next()
            .expect("id")
            .to_string()
    }

    async fn gone(pid: i32) -> bool {
        for _ in 0..100 {
            if !pid_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    // Regression: a command that outlived its timeout was kept as a job, so
    // a hung command never ended and held a job slot. The timeout kills it,
    // jobs or not, and the model gets the same error as without jobs.
    #[tokio::test]
    async fn a_command_past_its_timeout_is_killed_even_when_jobs_are_available() {
        let rig = JobRig::new();
        let pidfile = rig.dir.path().join("pid");
        let command = format!("echo $$ > {}; echo early; sleep 30", pidfile.display());
        let err = rig
            .run(json!({ "command": command, "timeout_secs": 1 }))
            .await
            .expect_err("a timeout is an error result");
        let text = err.to_string();
        assert!(text.contains("timed out after 1s"), "{text}");
        assert!(text.contains("The command was killed"), "{text}");
        assert!(text.contains("early"), "output so far is kept: {text}");
        assert!(rig.jobs.list("s1").is_empty(), "a timeout makes no job");
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("pid")
            .trim()
            .parse()
            .expect("number");
        assert!(gone(pid).await, "the command is killed, not handed over");
    }

    #[tokio::test]
    async fn a_run_without_jobs_still_kills_a_command_at_its_timeout() {
        let tool = ShellTool::new();
        let err = tool
            .run(
                json!({ "command": "sleep 30", "timeout_secs": 1 }),
                &ToolContext::new(TestDir::new().path()),
            )
            .await
            .into_result()
            .expect_err("no jobs, so it is killed");
        assert!(err.to_string().contains("timed out after 1s"), "{err}");
    }

    #[tokio::test]
    async fn a_trailing_ampersand_no_longer_blocks_until_the_timeout() {
        let rig = JobRig::new();
        let pidfile = rig.dir.path().join("pid");
        let command = format!("echo $$ > {}; sleep 100 &", pidfile.display());
        let out = rig
            .run(json!({ "command": command, "timeout_secs": 60 }))
            .await
            .expect("returns");
        assert!(out.starts_with("status: 0\n"), "{out}");
        assert!(
            out.contains("exited, but processes it started are still running"),
            "{out}"
        );
        let id = job_id_in(&out);
        let jobs = rig.jobs.list("s1");
        assert_eq!(jobs[0].id, id);
        assert_eq!(jobs[0].status, rb_schema::job::JobStatus::Running);
        let adopted_in = rig.dir.path().display().to_string();
        assert_eq!(
            jobs[0].cwd.as_deref(),
            Some(adopted_in.as_str()),
            "a job adopted from a foreground run knows where it started"
        );

        // Stopping the job takes the background sleep with it.
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("pid")
            .trim()
            .parse()
            .expect("number");
        rig.jobs
            .kill("s1", &id, crate::jobs::KillReason::Model)
            .await
            .expect("kill");
        assert!(gone(pid).await, "the process group must be gone");
    }

    /// Start `sleep` in the background with every stream redirected, the way
    /// a model starts a dev server: the shell exits with the capture pipes
    /// already closed. Returns the sleep's pid and the tool result.
    async fn run_redirected_background_sleep(rig: &JobRig) -> (i32, String) {
        let pidfile = rig.dir.path().join("pid");
        let command = format!(
            "sleep 100 > /dev/null 2>&1 & echo $! > {}",
            pidfile.display()
        );
        let out = rig
            .run(json!({ "command": command, "timeout_secs": 60 }))
            .await
            .expect("returns");
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("pid")
            .trim()
            .parse()
            .expect("number");
        (pid, out)
    }

    // Regression: `server > log 2>&1 &` left no process holding the capture
    // pipes, so the run ended as a plain exit and the process was neither a
    // job nor stopped by anything.
    #[tokio::test]
    async fn a_redirected_background_process_becomes_a_job() {
        let rig = JobRig::new();
        let (pid, out) = run_redirected_background_sleep(&rig).await;
        assert!(out.starts_with("status: 0\n"), "{out}");
        assert!(
            out.contains("exited, but processes it started are still running"),
            "{out}"
        );
        let jobs = rig.jobs.list("s1");
        assert_eq!(jobs.len(), 1, "{out}");
        assert_eq!(jobs[0].id, job_id_in(&out));
        assert_eq!(jobs[0].status, rb_schema::job::JobStatus::Running);
        assert!(pid_alive(pid));

        rig.jobs
            .kill("s1", &jobs[0].id, crate::jobs::KillReason::Model)
            .await
            .expect("kill");
        assert!(
            gone(pid).await,
            "stopping the job takes the process with it"
        );
    }

    #[tokio::test]
    async fn a_redirected_background_process_dies_with_its_session() {
        let rig = JobRig::new();
        let (pid, _) = run_redirected_background_sleep(&rig).await;
        assert!(pid_alive(pid));
        rig.jobs.close_session("s1").await;
        assert!(gone(pid).await, "no orphan after the session closed");
    }

    #[tokio::test]
    async fn a_redirected_background_process_dies_with_the_daemon() {
        let rig = JobRig::new();
        let (pid, _) = run_redirected_background_sleep(&rig).await;
        assert!(pid_alive(pid));
        rig.jobs.shutdown().await;
        assert!(gone(pid).await, "no orphan after the daemon shut down");
    }

    #[tokio::test]
    async fn a_command_that_ends_normally_makes_no_job() {
        let rig = JobRig::new();
        let out = rig
            .run(json!({ "command": "echo one; echo two >&2; exit 4" }))
            .await
            .expect("runs");
        assert_eq!(out, "status: 4\nstdout:\none\n\nstderr:\ntwo");
        assert!(rig.jobs.list("s1").is_empty());
    }

    #[tokio::test]
    async fn with_no_room_for_a_job_the_left_processes_are_stopped_and_it_says_why() {
        let rig = JobRig::with(JobOptions {
            per_session: 1,
            ..JobOptions::default()
        });
        // Fill the one slot.
        let ctx = rig.ctx();
        crate::jobs::start_background("sleep 60", rig.dir.path(), &ctx)
            .await
            .expect("first job");
        let pidfile = rig.dir.path().join("pid");
        let command = format!("sleep 60 & echo $! > {}; echo done", pidfile.display());
        let out = rig
            .run(json!({ "command": command, "timeout_secs": 30 }))
            .await
            .expect("the shell itself exited cleanly");
        assert!(out.starts_with("status: 0\n"), "{out}");
        assert!(out.contains("done"), "{out}");
        assert!(
            out.contains("processes the command left running were stopped"),
            "{out}"
        );
        assert!(out.contains("limit"), "{out}");
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("pid")
            .trim()
            .parse()
            .expect("number");
        assert!(
            gone(pid).await,
            "the refused processes are killed, not leaked"
        );
        rig.jobs.shutdown().await;
    }

    #[tokio::test]
    async fn a_command_reading_stdin_gets_end_of_file() {
        let tool = ShellTool::new();
        let out = tool
            .run(
                json!({ "command": "cat; echo after" }),
                &ToolContext::new(TestDir::new().path()),
            )
            .await
            .into_result()
            .expect("runs");
        assert!(out.contains("after"), "{out}");
    }

    #[tokio::test]
    async fn cancel_still_kills_even_when_jobs_are_available() {
        let rig = JobRig::new();
        let token = CancellationToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            canceller.cancel();
        });
        let ctx = ToolContext {
            cancel: Some(token.clone()),
            ..rig.ctx()
        };
        let err = ShellTool::new()
            .run(json!({ "command": "sleep 60", "timeout_secs": 60 }), &ctx)
            .await
            .into_result()
            .expect_err("cancelled");
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert!(rig.jobs.list("s1").is_empty(), "a cancel is not a handover");
    }
}
