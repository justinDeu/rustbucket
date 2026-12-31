//! Background shell jobs.
//!
//! `shell` with `run_in_background` starts the command here instead of
//! running it inside the turn. A job is a `sh -lc` process in its own process
//! group, detached from the turn: a cancelled turn does not touch it. Its
//! stdout and stderr merge into one log file under the session's tool-output
//! directory, so the model reads it with `read_file` like a spilled result or
//! with `job_output`.
//!
//! Lifetime. A job ends when its command ends, when `job_kill` or the user
//! stops it, when its session closes, when the last client of the
//! daemon leaves (after a grace, see `Engine::stop_jobs_if_abandoned`) and
//! when the daemon shuts down. Once a session is closed or the daemon is
//! shutting down, no job starts for it. The
//! daemon signals the whole process group, TERM first and KILL after a short
//! grace, so descendants go with the shell. The pipes are held by the
//! daemon, never by the turn.
//!
//! Notices. When a job ends, the manager emits [`JobEvent::Ended`] with a
//! [`ContentBlock::JobNotice`]. The daemon queues it on the session's wake
//! queue. Two consumers can take it: the agent loop at its next provider
//! request, and the idle-session wake. [`JobManager::claim_notice`] lets
//! exactly one of them win. A tool result that already told the model how the
//! job ended acknowledges the notice, and nobody delivers it. A job stopped
//! because no client was left (`KillReason::Abandoned`) only queues its
//! notice: the session is idle and unwatched, so the model hears of it with
//! its next turn.

use crate::exec::{BoxRead, Exec, ExecError, ProcessControl, ProcessHandle, Signal, shell_spec};
use crate::limits::{
    MAX_JOB_LOG_BYTES, MAX_JOB_READ_BYTES, MAX_JOB_WAIT_SECS, MAX_RETAINED_FINISHED_JOBS,
    MAX_RUNNING_JOBS_PER_SESSION, MAX_RUNNING_JOBS_TOTAL,
};
use crate::{
    Concurrency, PermissionParamSpec, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput,
    ToolPermissionSpec,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use rb_schema::job::{JobInfo, JobStatus};
use rb_schema::transcript::{ContentBlock, now_unix};
use serde_json::json;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Time a job gets to wind down on SIGTERM before SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(2);

/// Time to wait for the last bytes after the shell exits. A descendant that
/// left the group can hold a pipe open much longer; the readers keep going in
/// the background and the job does not wait for them.
const DRAIN_GRACE: Duration = Duration::from_millis(300);

/// How often a job whose shell has exited looks for processes left in its
/// group.
const GROUP_POLL: Duration = Duration::from_millis(200);

/// How often `job_output` with a wait looks for news.
const WAIT_POLL: Duration = Duration::from_millis(100);

/// Lines and bytes of output a notice carries.
const NOTICE_TAIL_LINES: usize = 20;
const NOTICE_TAIL_BYTES: u64 = 4 * 1024;

/// The job registry of a run that may start jobs, and where the session's
/// job logs go. The host puts it in the call's
/// [`ToolState`](crate::ToolState) for sessions that own jobs. A spawned
/// session owns its jobs until that run ends.
#[derive(Clone)]
pub struct JobsHandle {
    pub jobs: Arc<JobManager>,
    /// Directory the session's job logs go to.
    pub log_dir: PathBuf,
}

/// Who asked for a stop. It decides whether the model hears about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillReason {
    /// The model called `job_kill`: its tool result is the report.
    Model,
    /// The user stopped it from the jobs view: the model must learn of it.
    User,
    /// The session closed or the daemon is shutting down: nobody is left to
    /// tell.
    Teardown,
    /// No client is connected to the daemon. The session lives on, so the
    /// model must learn of it, but at its next turn: waking an idle session
    /// would run a turn nobody watches.
    Abandoned,
}

/// What the manager tells the daemon.
#[derive(Debug)]
pub enum JobEvent {
    /// A job started or changed state.
    Changed { session_id: String, job: JobInfo },
    /// A job ended and nobody has told the model yet. `notice` is a
    /// [`ContentBlock::JobNotice`]. With `wake` unset the notice waits for the
    /// session's next turn instead of starting one.
    Ended {
        session_id: String,
        job_id: String,
        notice: ContentBlock,
        wake: bool,
        /// Retain through asynchronous delivery, not just receipt of the event.
        delivery: JobDelivery,
    },
}

/// Keeps a job's output and completion delivery inside the checkpoint barrier.
#[derive(Debug)]
pub struct JobDelivery(Arc<AtomicUsize>);

impl JobDelivery {
    fn new(pending: Arc<AtomicUsize>) -> Self {
        pending.fetch_add(1, Ordering::SeqCst);
        Self(pending)
    }
}

impl Clone for JobDelivery {
    fn clone(&self) -> Self {
        Self::new(self.0.clone())
    }
}

impl Drop for JobDelivery {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Limits and timings of a manager. The defaults are the real ones; tests
/// shrink them.
#[derive(Clone, Debug)]
pub struct JobOptions {
    pub per_session: usize,
    pub total: usize,
    pub log_cap: u64,
    pub term_grace: Duration,
    pub drain_grace: Duration,
}

impl Default for JobOptions {
    fn default() -> Self {
        Self {
            per_session: MAX_RUNNING_JOBS_PER_SESSION,
            total: MAX_RUNNING_JOBS_TOTAL,
            log_cap: MAX_JOB_LOG_BYTES,
            term_grace: TERM_GRACE,
            drain_grace: DRAIN_GRACE,
        }
    }
}

/// Request to start a job.
pub struct StartJob<'a> {
    /// Where the command's process starts.
    pub exec: &'a Exec,
    pub session_id: &'a str,
    pub command: &'a str,
    pub cwd: &'a Path,
    pub log_dir: &'a Path,
}

/// A running foreground command to keep as a job. See [`JobManager::adopt`].
pub struct Adopt<'a> {
    pub session_id: &'a str,
    pub command: &'a str,
    /// Where the command started.
    pub cwd: &'a Path,
    pub log_dir: &'a Path,
    pub handle: Box<dyn ProcessHandle>,
    pub stdout: Option<BoxRead>,
    pub stderr: Option<BoxRead>,
    /// Output the caller already holds. It goes to the head of the log.
    pub already_written: &'a [u8],
}

/// A child ready to become a job, however it got here.
struct Launch<'a> {
    session_id: &'a str,
    command: &'a str,
    cwd: &'a Path,
    log_dir: &'a Path,
    handle: Box<dyn ProcessHandle>,
    stdout: Option<BoxRead>,
    stderr: Option<BoxRead>,
    already_written: &'a [u8],
}

const NOTICE_PENDING: u8 = 0;
const NOTICE_CLAIMED: u8 = 1;
const NOTICE_ACKNOWLEDGED: u8 = 2;

struct JobState {
    status: JobStatus,
    exit_code: Option<i32>,
    signal: Option<i32>,
    finished_at: Option<u64>,
    /// Wall-clock seconds from start to end.
    elapsed_secs: u64,
}

struct Job {
    id: String,
    session_id: String,
    command: String,
    /// Where the command started.
    cwd: PathBuf,
    /// Signals the job's process group and asks whether it is empty.
    control: Arc<dyn ProcessControl>,
    started_at: u64,
    started: Instant,
    log_path: PathBuf,
    log: LogSink,
    state: Mutex<JobState>,
    finished: watch::Sender<bool>,
    kill_reason: Mutex<Option<KillReason>>,
    read_cursor: Mutex<u64>,
    notice: AtomicU8,
}

impl Job {
    fn info(&self) -> JobInfo {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        JobInfo {
            id: self.id.clone(),
            command: self.command.clone(),
            status: state.status,
            exit_code: state.exit_code,
            signal: state.signal,
            started_at: self.started_at,
            finished_at: state.finished_at,
            log_path: self.log_path.display().to_string(),
            log_bytes: self.log.written(),
            cwd: Some(self.cwd.display().to_string()),
        }
    }

    fn status(&self) -> JobStatus {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).status
    }

    fn is_running(&self) -> bool {
        !self.status().is_terminal()
    }

    fn set_reason(&self, reason: KillReason) {
        let mut slot = self.kill_reason.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert(reason);
    }

    fn reason(&self) -> Option<KillReason> {
        *self.kill_reason.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The model has been told how this job ended; nobody delivers the
    /// notice. A notice some consumer already claimed stays claimed.
    fn acknowledge(&self) {
        let _ = self.notice.compare_exchange(
            NOTICE_PENDING,
            NOTICE_ACKNOWLEDGED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

/// The merged output file of a job, with a size cap. Writers are the two
/// pipe readers.
struct LogSink {
    file: Mutex<std::fs::File>,
    /// Bytes in the file. Updated after the write, so a reader that sees the
    /// number finds the bytes.
    written: AtomicU64,
    full: AtomicBool,
    cap: u64,
}

impl LogSink {
    fn written(&self) -> u64 {
        self.written.load(Ordering::Acquire)
    }

    /// Append `bytes`, up to the cap. The first write that crosses it adds a
    /// marker line and everything after is dropped: the caller keeps reading
    /// the pipe so the command never blocks on it.
    fn write(&self, bytes: &[u8]) {
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if self.full.load(Ordering::Acquire) {
            return;
        }
        let written = self.written.load(Ordering::Acquire);
        let take = (self.cap.saturating_sub(written) as usize).min(bytes.len());
        let mut added = 0u64;
        if take > 0 && file.write_all(&bytes[..take]).is_ok() {
            added += take as u64;
        }
        if take < bytes.len() {
            let marker = format!(
                "\n[output log full at {} bytes: the rest is discarded]\n",
                self.cap
            );
            if file.write_all(marker.as_bytes()).is_ok() {
                added += marker.len() as u64;
            }
            self.full.store(true, Ordering::Release);
        }
        self.written.fetch_add(added, Ordering::AcqRel);
    }
}

async fn pump<R: AsyncRead + Unpin>(mut reader: R, job: Arc<Job>, _delivery: JobDelivery) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => job.log.write(&chunk[..n]),
        }
    }
}

#[derive(Default)]
struct Registry {
    jobs: Vec<Arc<Job>>,
    /// Sessions that closed. A turn can outlive its session's close, and a
    /// job it starts then would have nobody left to stop it.
    closed_sessions: HashSet<String>,
    /// Set when the daemon starts to shut down, for the same reason.
    shutting_down: bool,
}

/// The daemon's background jobs, every session's.
pub struct JobManager {
    registry: Mutex<Registry>,
    pending_effects: Arc<AtomicUsize>,
    events: mpsc::UnboundedSender<JobEvent>,
    event_rx: Mutex<Option<mpsc::UnboundedReceiver<JobEvent>>>,
    options: JobOptions,
}

impl JobManager {
    pub fn new() -> Arc<Self> {
        Self::with_options(JobOptions::default())
    }

    pub fn with_options(options: JobOptions) -> Arc<Self> {
        let (events, rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            registry: Mutex::new(Registry::default()),
            pending_effects: Arc::default(),
            events,
            event_rx: Mutex::new(Some(rx)),
            options,
        })
    }

    /// The stream of [`JobEvent`]s. There is one consumer: the first caller
    /// gets it, later calls get `None`.
    pub fn take_events(&self) -> Option<mpsc::UnboundedReceiver<JobEvent>> {
        self.event_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Start `command` as a background job of the session.
    ///
    /// Fails, without starting anything, when the session or the daemon is at
    /// its limit of running jobs.
    pub async fn start(&self, request: StartJob<'_>) -> Result<JobInfo> {
        // Refuse before anything starts, and again once it has: the lock is
        // not held while the process spawns.
        self.check_limits(
            &self.registry.lock().unwrap_or_else(|e| e.into_inner()),
            request.session_id,
        )?;

        let spec = shell_spec(request.command, request.cwd);
        let mut handle = request.exec.spawn(spec).await.map_err(|e| match e {
            ExecError::Spawn { source, .. } => anyhow!("cannot start the command: {source}"),
            other => anyhow!("cannot start the command: {other}"),
        })?;
        if handle.pid().is_none() {
            return Err(anyhow!(
                "the command exited before it reported a process id"
            ));
        }
        let stdout = handle.take_stdout();
        let stderr = handle.take_stderr();
        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(limit) = self.check_limits(&registry, request.session_id) {
            handle.control().signal(Signal::Kill);
            return Err(limit);
        }
        self.register(
            registry,
            Launch {
                session_id: request.session_id,
                command: request.command,
                cwd: request.cwd,
                log_dir: request.log_dir,
                handle,
                stdout,
                stderr,
                already_written: &[],
            },
        )
    }

    /// Take over a command that started in the foreground and keep it running
    /// as a job: one whose shell exited and left processes behind.
    /// `already_written` is the output the caller captured so far. It goes to
    /// the log first and counts as read, since the model has it in the tool
    /// result.
    ///
    /// When the session or the daemon is at its job limit, or is closing,
    /// there is no room: the command's process group is killed and the error
    /// says why.
    pub fn adopt(&self, adopt: Adopt<'_>) -> Result<JobInfo> {
        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(limit) = self.check_limits(&registry, adopt.session_id) {
            adopt.handle.control().signal(Signal::Kill);
            return Err(limit);
        }
        self.register(
            registry,
            Launch {
                session_id: adopt.session_id,
                command: adopt.command,
                cwd: adopt.cwd,
                log_dir: adopt.log_dir,
                handle: adopt.handle,
                stdout: adopt.stdout,
                stderr: adopt.stderr,
                already_written: adopt.already_written,
            },
        )
    }

    fn check_limits(&self, registry: &Registry, session_id: &str) -> Result<()> {
        if registry.shutting_down {
            return Err(anyhow!(
                "the daemon is shutting down, so no background job can start"
            ));
        }
        if registry.closed_sessions.contains(session_id) {
            return Err(anyhow!(
                "this session is closed, so no background job can start"
            ));
        }
        let running: Vec<&Arc<Job>> = registry.jobs.iter().filter(|j| j.is_running()).collect();
        let session_running = running
            .iter()
            .filter(|j| j.session_id == session_id)
            .count();
        if session_running >= self.options.per_session {
            return Err(anyhow!(
                "this session already has {session_running} background jobs running, the \
                 limit. Stop one with job_kill or wait for one to finish, then start this \
                 command again."
            ));
        }
        if running.len() >= self.options.total {
            return Err(anyhow!(
                "the daemon is running {} background jobs across all sessions, the limit. \
                 Wait for one to finish, then start this command again.",
                running.len()
            ));
        }
        Ok(())
    }

    /// Make the job's log, enter it in the registry and hand the child to its
    /// supervisor.
    fn register(
        &self,
        mut registry: std::sync::MutexGuard<'_, Registry>,
        launch: Launch<'_>,
    ) -> Result<JobInfo> {
        let Launch {
            session_id,
            command,
            cwd,
            log_dir,
            handle,
            stdout,
            stderr,
            already_written,
        } = launch;
        let control = handle.control();
        let made = std::fs::create_dir_all(log_dir)
            .map_err(|e| anyhow!("cannot create {}: {e}", log_dir.display()))
            .and_then(|()| create_log(log_dir, &registry));
        let (id, log_path, file) = match made {
            Ok(made) => made,
            Err(e) => {
                // The command is running and nobody can reach it.
                control.signal(Signal::Kill);
                return Err(e);
            }
        };
        let log = LogSink {
            file: Mutex::new(file),
            written: AtomicU64::new(0),
            full: AtomicBool::new(false),
            cap: self.options.log_cap,
        };
        log.write(already_written);
        let read_from = log.written();

        let delivery = JobDelivery::new(self.pending_effects.clone());
        let (finished, _) = watch::channel(false);
        let job = Arc::new(Job {
            id,
            session_id: session_id.to_string(),
            command: command.to_string(),
            cwd: cwd.to_path_buf(),
            control,
            started_at: now_unix(),
            started: Instant::now(),
            log_path,
            log,
            state: Mutex::new(JobState {
                status: JobStatus::Running,
                exit_code: None,
                signal: None,
                finished_at: None,
                elapsed_secs: 0,
            }),
            finished,
            kill_reason: Mutex::new(None),
            read_cursor: Mutex::new(read_from),
            notice: AtomicU8::new(NOTICE_PENDING),
        });

        prune_finished(&mut registry, session_id);
        registry.jobs.push(job.clone());
        drop(registry);

        let info = job.info();
        let _ = self.events.send(JobEvent::Changed {
            session_id: job.session_id.clone(),
            job: info.clone(),
        });
        tokio::spawn(supervise(
            job,
            handle,
            stdout,
            stderr,
            self.events.clone(),
            self.options.drain_grace,
            delivery,
        ));
        Ok(info)
    }

    fn find(&self, session_id: &str, job_id: &str) -> Option<Arc<Job>> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .iter()
            .find(|j| j.id == job_id && j.session_id == session_id)
            .cloned()
    }

    /// Includes pipe readers and queued/in-flight completion delivery even
    /// after the process is terminal or its registry entry has been pruned.
    pub fn has_unsettled_work(&self) -> bool {
        self.pending_effects.load(Ordering::SeqCst) != 0
    }

    /// The session's jobs, oldest first.
    pub fn list(&self, session_id: &str) -> Vec<JobInfo> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .iter()
            .filter(|j| j.session_id == session_id)
            .map(|j| j.info())
            .collect()
    }

    /// A running job of any session, with its session id, oldest first.
    pub fn first_running(&self) -> Option<(String, JobInfo)> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .iter()
            .find(|j| j.is_running())
            .map(|j| (j.session_id.clone(), j.info()))
    }

    /// Every running job of every session, with its session id, oldest
    /// first.
    pub fn running(&self) -> Vec<(String, JobInfo)> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .iter()
            .filter(|j| j.is_running())
            .map(|j| (j.session_id.clone(), j.info()))
            .collect()
    }

    /// True while any job of any session is running.
    pub fn any_running(&self) -> bool {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .iter()
            .any(|j| j.is_running())
    }

    /// Take the right to deliver a job's notice. True for exactly one caller
    /// and only when nobody acknowledged the notice first.
    pub fn claim_notice(&self, job_id: &str) -> bool {
        let job = self
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .iter()
            .find(|j| j.id == job_id)
            .cloned();
        match job {
            Some(job) => job
                .notice
                .compare_exchange(
                    NOTICE_PENDING,
                    NOTICE_CLAIMED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok(),
            // The session closed and took its jobs along.
            None => false,
        }
    }

    /// Whether a job's notice is still owed: neither claimed nor
    /// acknowledged. Looking takes nothing.
    pub fn notice_pending(&self, job_id: &str) -> bool {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .iter()
            .find(|j| j.id == job_id)
            .is_some_and(|job| job.notice.load(Ordering::Acquire) == NOTICE_PENDING)
    }

    /// Stop a job: SIGTERM to its process group, SIGKILL after the grace.
    /// Returns once the job has ended. Stopping an ended job is not an error
    /// and changes nothing.
    pub async fn kill(
        &self,
        session_id: &str,
        job_id: &str,
        reason: KillReason,
    ) -> Result<JobInfo> {
        let job = self
            .find(session_id, job_id)
            .ok_or_else(|| unknown_job(job_id))?;
        self.stop(&job, reason).await;
        Ok(job.info())
    }

    async fn stop(&self, job: &Arc<Job>, reason: KillReason) {
        if job.is_running() {
            job.set_reason(reason);
            let mut done = job.finished.subscribe();
            job.control.signal(Signal::Term);
            if !wait_finished(&mut done, self.options.term_grace).await {
                job.control.signal(Signal::Kill);
                wait_finished(&mut done, Duration::from_secs(2)).await;
            }
        }
        if reason == KillReason::Model {
            job.acknowledge();
        }
    }

    /// Wait without signalling or claiming output. A child at a safe
    /// restart boundary holds its session here so teardown cannot kill a
    /// server that still belongs to the old daemon.
    pub async fn wait_session_jobs(&self, session_id: &str) {
        let pending: Vec<_> = {
            let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            registry
                .jobs
                .iter()
                .filter(|job| job.session_id == session_id)
                .filter_map(|job| {
                    let done = job.finished.subscribe();
                    job.is_running().then_some(done)
                })
                .collect()
        };
        for mut done in pending {
            let _ = done.wait_for(|finished| *finished).await;
        }
    }

    /// Stop every job of the session and forget them. Called when the
    /// session closes. Nothing starts for the session afterwards, until
    /// [`JobManager::reopen_session`].
    pub async fn close_session(&self, session_id: &str) {
        let jobs: Vec<Arc<Job>> = {
            let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            registry.closed_sessions.insert(session_id.to_string());
            let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut registry.jobs)
                .into_iter()
                .partition(|j| j.session_id == session_id);
            registry.jobs = rest;
            mine
        };
        futures_util::future::join_all(jobs.iter().map(|job| self.stop(job, KillReason::Teardown)))
            .await;
    }

    /// A closed session was opened again (a resume reuses the id): it may
    /// have jobs once more.
    pub fn reopen_session(&self, session_id: &str) {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed_sessions
            .remove(session_id);
    }

    /// Stop the jobs that are running, in every session, and keep them
    /// listed. Called when no client is connected to the daemon any more. The
    /// sessions stay open, so each job leaves a notice for its model.
    pub async fn stop_all_running(&self) {
        let jobs: Vec<Arc<Job>> = self
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jobs
            .iter()
            .filter(|j| j.is_running())
            .cloned()
            .collect();
        futures_util::future::join_all(
            jobs.iter().map(|job| self.stop(job, KillReason::Abandoned)),
        )
        .await;
    }

    /// Stop every job of every session. Called when the daemon shuts down.
    /// Nothing starts afterwards.
    pub async fn shutdown(&self) {
        let jobs: Vec<Arc<Job>> = {
            let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            registry.shutting_down = true;
            std::mem::take(&mut registry.jobs)
        };
        futures_util::future::join_all(jobs.iter().map(|job| self.stop(job, KillReason::Teardown)))
            .await;
    }

    /// Read a job's output and report its state.
    ///
    /// Without `tail_lines` the result is what the job wrote since the last
    /// read of it, so repeated calls walk the log without repeating
    /// themselves. With `tail_lines` it is the last lines of the whole log.
    /// Either way the next plain read starts after what this one returned.
    ///
    /// With `wait` the call returns early only when there is news: new output
    /// or the end of the job. A cancelled turn ends the wait.
    pub async fn read_output(
        &self,
        session_id: &str,
        job_id: &str,
        tail_lines: Option<usize>,
        wait: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<JobOutput> {
        let job = self
            .find(session_id, job_id)
            .ok_or_else(|| unknown_job(job_id))?;

        if !wait.is_zero() && tail_lines.is_none() {
            let deadline = Instant::now() + wait;
            loop {
                let cursor = *job.read_cursor.lock().unwrap_or_else(|e| e.into_inner());
                if job.log.written() > cursor || !job.is_running() {
                    break;
                }
                if Instant::now() >= deadline || cancel.is_some_and(|c| c.is_cancelled()) {
                    break;
                }
                tokio::time::sleep(WAIT_POLL).await;
            }
        }

        let len = job.log.written();
        // Whatever the job reports as written is in the file: the sink writes
        // before it counts.
        let mut cursor = job.read_cursor.lock().unwrap_or_else(|e| e.into_inner());
        let (start, skipped_bytes) = match tail_lines {
            Some(_) => (len.saturating_sub(MAX_JOB_READ_BYTES), 0),
            None => {
                let unread = len.saturating_sub(*cursor);
                if unread > MAX_JOB_READ_BYTES {
                    (len - MAX_JOB_READ_BYTES, len - MAX_JOB_READ_BYTES - *cursor)
                } else {
                    (*cursor, 0)
                }
            }
        };
        let bytes = read_range(&job.log_path, start, len)
            .map_err(|e| anyhow!("cannot read {}: {e}", job.log_path.display()))?;
        *cursor = len;
        drop(cursor);

        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        // A read that skipped ahead starts mid-line: drop the fragment. A read
        // from the cursor starts where the last one ended, on a line boundary.
        let skipped_ahead = skipped_bytes > 0 || (tail_lines.is_some() && start > 0);
        if skipped_ahead && let Some(newline) = text.find('\n') {
            text.drain(..=newline);
        }
        if let Some(n) = tail_lines {
            text = last_lines(&text, n);
        }

        let info = job.info();
        if info.status.is_terminal() {
            // The model now knows how the job ended.
            job.acknowledge();
        }
        Ok(JobOutput {
            info,
            text,
            skipped_bytes,
            tail: tail_lines.is_some(),
        })
    }
}

impl Drop for JobManager {
    /// A manager that goes away with jobs running kills them. The daemon
    /// shuts the manager down first, so this is the net under abnormal paths.
    fn drop(&mut self) {
        let registry = self.registry.get_mut().unwrap_or_else(|e| e.into_inner());
        for job in &registry.jobs {
            if job.is_running() {
                job.control.signal(Signal::Kill);
            }
        }
    }
}

/// One `job_output` read.
pub struct JobOutput {
    pub info: JobInfo,
    pub text: String,
    /// Bytes of unread output skipped because there was more than one call
    /// returns.
    pub skipped_bytes: u64,
    pub tail: bool,
}

fn unknown_job(job_id: &str) -> anyhow::Error {
    anyhow!(
        "unknown job: {job_id}. Jobs live as long as their session and the daemon; one \
         started before a restart is gone."
    )
}

/// Make the log file with a fresh id. Ids are short because the model types
/// them back; a clash with a live job or an old file draws another.
fn create_log(dir: &Path, registry: &Registry) -> Result<(String, PathBuf, std::fs::File)> {
    for _ in 0..16 {
        let id = format!("job_{}", &uuid::Uuid::new_v4().simple().to_string()[..6]);
        if registry.jobs.iter().any(|j| j.id == id) {
            continue;
        }
        let path = dir.join(format!("{id}.log"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((id, path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(anyhow!("cannot create {}: {e}", path.display())),
        }
    }
    Err(anyhow!("cannot find a free job id"))
}

/// Drop the oldest finished jobs of the session beyond the retention limit.
/// A job whose notice nobody delivered yet stays: dropping it would lose the
/// only report of how it ended.
fn prune_finished(registry: &mut Registry, session_id: &str) {
    let prunable = |job: &Job| {
        job.session_id == session_id
            && !job.is_running()
            && job.notice.load(Ordering::Acquire) != NOTICE_PENDING
    };
    let finished = registry.jobs.iter().filter(|j| prunable(j)).count();
    let mut excess = finished.saturating_sub(MAX_RETAINED_FINISHED_JOBS.saturating_sub(1));
    registry.jobs.retain(|job| {
        if excess > 0 && prunable(job) {
            excess -= 1;
            false
        } else {
            true
        }
    });
}

async fn wait_finished(done: &mut watch::Receiver<bool>, limit: Duration) -> bool {
    tokio::time::timeout(limit, done.wait_for(|finished| *finished))
        .await
        .is_ok_and(|r| r.is_ok())
}

/// Own the child until its process group is empty, then record how the shell
/// ended and tell the daemon.
///
/// The job is the whole group, not just the shell: `server &` leaves the shell
/// gone at once and the server running, and that is a job still running.
async fn supervise(
    job: Arc<Job>,
    mut handle: Box<dyn ProcessHandle>,
    stdout: Option<BoxRead>,
    stderr: Option<BoxRead>,
    events: mpsc::UnboundedSender<JobEvent>,
    drain_grace: Duration,
    delivery: JobDelivery,
) {
    let out = stdout.map(|r| tokio::spawn(pump(r, job.clone(), delivery.clone())));
    let err = stderr.map(|r| tokio::spawn(pump(r, job.clone(), delivery.clone())));

    let exit = handle.wait().await;
    // The shell is gone. What it started in the group keeps the job alive.
    // The pipes close with the last of those processes, so the readers above
    // keep logging meanwhile.
    while job.control.group_alive() {
        tokio::time::sleep(GROUP_POLL).await;
    }

    // The last bytes may still be in the pipes. Wait a moment for them. A
    // process that left the group may hold a pipe open much longer, so the
    // readers run on after that and the job does not wait for them.
    let _ = tokio::time::timeout(drain_grace, async {
        if let Some(out) = out {
            let _ = out.await;
        }
        if let Some(err) = err {
            let _ = err.await;
        }
    })
    .await;

    let reason = job.reason();
    let (status, exit_code, signal) = classify(exit.ok(), reason);
    {
        let mut state = job.state.lock().unwrap_or_else(|e| e.into_inner());
        state.status = status;
        state.exit_code = exit_code;
        state.signal = signal;
        state.finished_at = Some(now_unix());
        state.elapsed_secs = job.started.elapsed().as_secs();
    }
    // A stop by the model or a teardown has its own report.
    if matches!(reason, Some(KillReason::Model | KillReason::Teardown)) {
        job.acknowledge();
    }
    let _ = job.finished.send(true);

    let _ = events.send(JobEvent::Changed {
        session_id: job.session_id.clone(),
        job: job.info(),
    });
    if job.notice.load(Ordering::Acquire) == NOTICE_PENDING {
        let notice = build_notice(&job);
        let _ = events.send(JobEvent::Ended {
            session_id: job.session_id.clone(),
            job_id: job.id.clone(),
            notice,
            wake: reason != Some(KillReason::Abandoned),
            delivery,
        });
    }
}

fn classify(
    exit: Option<ExitStatus>,
    reason: Option<KillReason>,
) -> (JobStatus, Option<i32>, Option<i32>) {
    let (code, signal) = match exit {
        Some(status) => (status.code(), status.signal()),
        None => (None, None),
    };
    if reason.is_some() {
        return (JobStatus::Killed, code, signal);
    }
    match (code, signal) {
        (Some(code), _) => (JobStatus::Exited, Some(code), None),
        (None, Some(signal)) => (JobStatus::Signaled, None, Some(signal)),
        (None, None) => (JobStatus::Exited, None, None),
    }
}

fn build_notice(job: &Job) -> ContentBlock {
    let info = job.info();
    let tail = read_range(
        &job.log_path,
        info.log_bytes.saturating_sub(NOTICE_TAIL_BYTES),
        info.log_bytes,
    )
    .map(|bytes| {
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if info.log_bytes > NOTICE_TAIL_BYTES
            && let Some(newline) = text.find('\n')
        {
            text.drain(..=newline);
        }
        last_lines(&text, NOTICE_TAIL_LINES)
    })
    .unwrap_or_default();
    ContentBlock::JobNotice {
        id: info.id,
        command: info.command,
        status: info.status,
        exit_code: info.exit_code,
        signal: info.signal,
        log_path: info.log_path,
        last_output: if tail.trim().is_empty() {
            None
        } else {
            Some(tail)
        },
        elapsed_seconds: job
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed_secs,
    }
}

fn read_range(path: &Path, from: u64, to: u64) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(to.saturating_sub(from)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The last `n` lines of `text`, without a trailing newline.
fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end_matches('\n').lines().collect();
    let from = lines.len().saturating_sub(n);
    lines[from..].join("\n")
}

fn describe_status(info: &JobInfo) -> String {
    match (info.status, info.exit_code, info.signal) {
        (JobStatus::Running, ..) => "running".to_string(),
        (JobStatus::Exited, Some(code), _) => format!("exited (code {code})"),
        (JobStatus::Exited, None, _) => "exited".to_string(),
        (JobStatus::Signaled, _, Some(sig)) => format!("ended by signal {sig}"),
        (JobStatus::Signaled, ..) => "ended by a signal".to_string(),
        (JobStatus::Killed, ..) => "killed".to_string(),
    }
}

/// The job registry of a call, or why it has none. `what` is the subject of
/// the sentence: "job_output is", "Background jobs are".
fn require_jobs<'a>(ctx: &'a ToolContext, what: &str) -> Result<&'a JobsHandle> {
    ctx.state
        .get::<JobsHandle>()
        .ok_or_else(|| anyhow!("{what} not available to this agent"))
}

/// Start `command` as a background job and report it to the model. The one
/// place `shell`'s `run_in_background` ends up.
pub(crate) async fn start_background(
    command: &str,
    cwd: &Path,
    ctx: &ToolContext,
) -> Result<String> {
    let handle = require_jobs(ctx, "Background jobs are")?;
    let info = handle
        .jobs
        .start(StartJob {
            exec: &ctx.exec,
            session_id: &ctx.session_id,
            command,
            cwd,
            log_dir: &handle.log_dir,
        })
        .await?;
    Ok(format!(
        "Started background job {id}.\n\
         command: {command}\n\
         log: {log}\n\
         The command runs detached from this turn. You are told when it exits, so do not \
         poll. Read output so far with job_output, stop it with job_kill.",
        id = info.id,
        log = info.log_path,
    ))
}

/// Reads a background job's output and state.
pub struct JobOutputTool {
    descriptor: ToolDescriptor,
}

impl JobOutputTool {
    pub fn new() -> Self {
        Self {
            descriptor: ToolDescriptor {
                name: "job_output".to_string(),
                description: "New output of a background job since the last read (or its last \
                    `tail_lines` lines), with its status and log path. `wait_secs` waits \
                    for output or the end."
                    .to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "job_id": {
                            "type": "string"
                        },
                        "tail_lines": {
                            "type": "integer"
                        },
                        "wait_secs": {
                            "type": "integer",
                            "description": "Max 300"
                        }
                    },
                    "required": ["job_id"]
                }),
                category: ToolCategory::Read,
                permission: ToolPermissionSpec {
                    category: ToolCategory::Read,
                    params: vec![],
                },
                concurrency: Concurrency::Exclusive,
            },
        }
    }
}

impl Default for JobOutputTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for JobOutputTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        self.execute(args, ctx).await.into()
    }
}

impl JobOutputTool {
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let handle = require_jobs(ctx, "job_output is")?;
        let job_id = args
            .get("job_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("job_output requires {{\"job_id\": \"...\"}}"))?;
        let tail_lines = args
            .get("tail_lines")
            .and_then(|v| v.as_u64())
            .map(|n| n.clamp(1, 10_000) as usize);
        let wait = Duration::from_secs(
            args.get("wait_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .min(MAX_JOB_WAIT_SECS),
        );
        let out = handle
            .jobs
            .read_output(
                &ctx.session_id,
                job_id,
                tail_lines,
                wait,
                ctx.cancel.as_ref(),
            )
            .await?;
        Ok(render_output(&out))
    }
}

fn render_output(out: &JobOutput) -> String {
    let mut text = format!(
        "job: {}\nstatus: {}\nlog: {}\n",
        out.info.id,
        describe_status(&out.info),
        out.info.log_path
    );
    if out.skipped_bytes > 0 {
        text.push_str(&format!(
            "[{} bytes of older unread output skipped: read the log for them]\n",
            out.skipped_bytes
        ));
    }
    let header = if out.tail {
        "--- last lines ---"
    } else {
        "--- new output ---"
    };
    text.push_str(header);
    text.push('\n');
    if out.text.trim().is_empty() {
        text.push_str(if out.tail {
            "(log is empty)"
        } else {
            "(nothing new)"
        });
    } else {
        text.push_str(out.text.trim_end());
    }
    text
}

/// Stops a background job.
pub struct JobKillTool {
    descriptor: ToolDescriptor,
}

impl JobKillTool {
    pub fn new() -> Self {
        Self {
            descriptor: ToolDescriptor {
                name: "job_kill".to_string(),
                description:
                    "Stop a background job and its process group. Returns the final state."
                        .to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "job_id": {
                            "type": "string"
                        }
                    },
                    "required": ["job_id"]
                }),
                category: ToolCategory::Execute,
                permission: ToolPermissionSpec {
                    category: ToolCategory::Execute,
                    params: Vec::<PermissionParamSpec>::new(),
                },
                concurrency: Concurrency::Exclusive,
            },
        }
    }
}

impl Default for JobKillTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for JobKillTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        self.execute(args, ctx).await.into()
    }
}

impl JobKillTool {
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        let handle = require_jobs(ctx, "job_kill is")?;
        let job_id = args
            .get("job_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("job_kill requires {{\"job_id\": \"...\"}}"))?;
        let info = handle
            .jobs
            .kill(&ctx.session_id, job_id, KillReason::Model)
            .await?;
        Ok(format!(
            "job: {}\nstatus: {}\nlog: {}",
            info.id,
            describe_status(&info),
            info.log_path
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn fast_options() -> JobOptions {
        JobOptions {
            term_grace: Duration::from_millis(300),
            drain_grace: Duration::from_millis(100),
            ..JobOptions::default()
        }
    }

    struct Rig {
        manager: Arc<JobManager>,
        events: mpsc::UnboundedReceiver<JobEvent>,
        dir: tempfile::TempDir,
    }

    impl Rig {
        fn new() -> Self {
            Self::with(fast_options())
        }

        fn with(options: JobOptions) -> Self {
            let manager = JobManager::with_options(options);
            let events = manager.take_events().expect("events");
            Self {
                manager,
                events,
                dir: tempfile::tempdir().expect("tempdir"),
            }
        }

        async fn start(&self, session: &str, command: &str) -> Result<JobInfo> {
            self.manager
                .start(StartJob {
                    exec: &Exec::local(),
                    session_id: session,
                    command,
                    cwd: self.dir.path(),
                    log_dir: &self.dir.path().join("jobs"),
                })
                .await
        }

        /// Next event, failing the test after a few seconds.
        async fn next(&mut self) -> JobEvent {
            tokio::time::timeout(Duration::from_secs(10), self.events.recv())
                .await
                .expect("an event within 10s")
                .expect("event channel open")
        }

        /// Events until the job shows a terminal state.
        async fn until_ended(&mut self, job_id: &str) -> (JobInfo, Vec<JobEvent>) {
            let mut others = Vec::new();
            loop {
                match self.next().await {
                    JobEvent::Changed { job, .. }
                        if job.id == job_id && job.status.is_terminal() =>
                    {
                        return (job, others);
                    }
                    other => others.push(other),
                }
            }
        }

        /// No further event arrives for a moment.
        async fn quiet(&mut self) -> bool {
            tokio::time::timeout(Duration::from_millis(400), self.events.recv())
                .await
                .is_err()
        }
    }

    #[tokio::test]
    async fn a_job_runs_detached_and_logs_both_streams() {
        let mut rig = Rig::new();
        let info = rig
            .start("s1", "echo out; echo err >&2; exit 3")
            .await
            .expect("start");
        assert_eq!(info.status, JobStatus::Running);
        assert!(info.id.starts_with("job_"));
        let started_in = rig.dir.path().display().to_string();
        assert_eq!(info.cwd.as_deref(), Some(started_in.as_str()));
        let (done, _) = rig.until_ended(&info.id).await;
        assert_eq!(done.status, JobStatus::Exited);
        assert_eq!(done.exit_code, Some(3));
        assert_eq!(done.cwd, info.cwd, "the end keeps the directory");
        let log = std::fs::read_to_string(&done.log_path).expect("log");
        assert!(log.contains("out"), "{log}");
        assert!(log.contains("err"), "{log}");
        assert_eq!(done.log_bytes, log.len() as u64);
    }

    #[tokio::test]
    async fn the_start_returns_before_the_command_ends() {
        let rig = Rig::new();
        let info = rig.start("s1", "sleep 30").await.expect("start");
        assert!(rig.manager.any_running());
        let pgid = rig
            .manager
            .find("s1", &info.id)
            .expect("job")
            .control
            .clone();
        assert!(pgid.group_alive());
        rig.manager.shutdown().await;
        for _ in 0..50 {
            if !pgid.group_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!pgid.group_alive());
    }

    #[tokio::test]
    async fn exit_emits_one_notice_with_status_and_last_lines() {
        let mut rig = Rig::new();
        let info = rig
            .start("s1", "for i in 1 2 3; do echo line $i; done; exit 7")
            .await
            .expect("start");
        let mut notices = Vec::new();
        loop {
            match rig.next().await {
                JobEvent::Ended { job_id, notice, .. } => {
                    assert_eq!(job_id, info.id);
                    notices.push(notice);
                    break;
                }
                JobEvent::Changed { .. } => {}
            }
        }
        assert!(rig.quiet().await, "exactly one notice");
        let ContentBlock::JobNotice {
            id,
            status,
            exit_code,
            last_output,
            log_path,
            ..
        } = &notices[0]
        else {
            panic!("expected a job notice, got {:?}", notices[0]);
        };
        assert_eq!(id, &info.id);
        assert_eq!(*status, JobStatus::Exited);
        assert_eq!(*exit_code, Some(7));
        assert_eq!(log_path, &info.log_path);
        assert_eq!(last_output.as_deref(), Some("line 1\nline 2\nline 3"));
    }

    #[tokio::test]
    async fn kill_by_the_model_reports_in_its_result_and_sends_no_notice() {
        let mut rig = Rig::new();
        let info = rig.start("s1", "sleep 60").await.expect("start");
        let killed = rig
            .manager
            .kill("s1", &info.id, KillReason::Model)
            .await
            .expect("kill");
        assert_eq!(killed.status, JobStatus::Killed);
        let (_, others) = rig.until_ended(&info.id).await;
        assert!(
            others.iter().all(|e| !matches!(e, JobEvent::Ended { .. })),
            "no notice for a stop the model asked for"
        );
        assert!(rig.quiet().await);
        assert!(!rig.manager.claim_notice(&info.id), "nothing left to claim");
    }

    #[tokio::test]
    async fn kill_by_the_user_wakes_the_model() {
        let mut rig = Rig::new();
        let info = rig.start("s1", "sleep 60").await.expect("start");
        rig.manager
            .kill("s1", &info.id, KillReason::User)
            .await
            .expect("kill");
        let mut saw_notice = false;
        for _ in 0..3 {
            if let JobEvent::Ended { notice, wake, .. } = rig.next().await {
                let ContentBlock::JobNotice { status, .. } = notice else {
                    panic!("not a job notice");
                };
                assert_eq!(status, JobStatus::Killed);
                assert!(wake, "a stop the user asked for wakes an idle session");
                saw_notice = true;
                break;
            }
        }
        assert!(saw_notice);
    }

    #[tokio::test]
    async fn kill_escalates_to_sigkill_when_term_is_ignored() {
        let mut rig = Rig::new();
        let info = rig
            .start("s1", "trap '' TERM; while :; do sleep 1; done")
            .await
            .expect("start");
        // Let the shell install the trap.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let killed = rig
            .manager
            .kill("s1", &info.id, KillReason::Model)
            .await
            .expect("kill");
        assert_eq!(killed.status, JobStatus::Killed);
        let _ = rig.until_ended(&info.id).await;
    }

    #[tokio::test]
    async fn kill_takes_the_whole_process_group() {
        let rig = Rig::new();
        let info = rig
            .start("s1", "sleep 100 & sleep 100 & wait")
            .await
            .expect("start");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pgid = rig
            .manager
            .find("s1", &info.id)
            .expect("job")
            .control
            .clone();
        assert!(pgid.group_alive());
        rig.manager
            .kill("s1", &info.id, KillReason::Model)
            .await
            .expect("kill");
        // The kernel reaps the descendants asynchronously.
        for _ in 0..50 {
            if !pgid.group_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!pgid.group_alive(), "descendants must die with the shell");
    }

    #[tokio::test]
    async fn a_job_runs_while_anything_it_started_runs() {
        let rig = Rig::new();
        // The shell exits at once; the background sleep keeps the job alive.
        let info = rig.start("s1", "sleep 100 &").await.expect("start");
        let pgid = rig
            .manager
            .find("s1", &info.id)
            .expect("job")
            .control
            .clone();
        tokio::time::sleep(Duration::from_millis(800)).await;
        let listed = rig.manager.list("s1");
        assert_eq!(
            listed[0].status,
            JobStatus::Running,
            "the shell is gone, the job is not"
        );
        assert!(pgid.group_alive());

        // It ends, with the shell's status, when the last process is gone.
        rig.manager
            .kill("s1", &info.id, KillReason::Model)
            .await
            .expect("kill");
        for _ in 0..50 {
            if !pgid.group_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!pgid.group_alive());
    }

    #[tokio::test]
    async fn a_job_ends_when_its_group_empties_with_the_shells_exit_code() {
        let mut rig = Rig::new();
        let info = rig.start("s1", "sleep 0.8 & exit 5").await.expect("start");
        let began = Instant::now();
        let (done, _) = rig.until_ended(&info.id).await;
        assert!(
            began.elapsed() >= Duration::from_millis(600),
            "ended before the background sleep did: {:?}",
            began.elapsed()
        );
        assert_eq!(done.status, JobStatus::Exited);
        assert_eq!(done.exit_code, Some(5));
    }

    #[tokio::test]
    async fn closing_the_session_stops_what_the_shell_left_behind() {
        let rig = Rig::new();
        let info = rig.start("s1", "sleep 100 &").await.expect("start");
        let pgid = rig
            .manager
            .find("s1", &info.id)
            .expect("job")
            .control
            .clone();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(pgid.group_alive(), "the background sleep is there");
        rig.manager.close_session("s1").await;
        for _ in 0..50 {
            if !pgid.group_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!pgid.group_alive(), "no orphan after the session closed");
    }

    #[tokio::test]
    async fn limits_cap_running_jobs_per_session_and_in_total() {
        let rig = Rig::with(JobOptions {
            per_session: 2,
            total: 3,
            ..fast_options()
        });
        rig.start("s1", "sleep 60").await.expect("first");
        rig.start("s1", "sleep 60").await.expect("second");
        let refused = rig
            .start("s1", "sleep 60")
            .await
            .expect_err("third in one session");
        assert!(refused.to_string().contains("limit"), "{refused}");
        rig.start("s2", "sleep 60").await.expect("another session");
        let refused = rig
            .start("s3", "sleep 60")
            .await
            .expect_err("past the daemon total");
        assert!(
            refused.to_string().contains("across all sessions"),
            "{refused}"
        );
        rig.manager.shutdown().await;
    }

    #[tokio::test]
    async fn a_finished_job_frees_its_slot() {
        let mut rig = Rig::with(JobOptions {
            per_session: 1,
            ..fast_options()
        });
        let first = rig.start("s1", "true").await.expect("first");
        rig.until_ended(&first.id).await;
        rig.start("s1", "sleep 60")
            .await
            .expect("slot is free again");
        rig.manager.shutdown().await;
    }

    #[tokio::test]
    async fn the_log_stops_at_the_cap_and_the_command_is_not_blocked() {
        let mut rig = Rig::with(JobOptions {
            log_cap: 4096,
            ..fast_options()
        });
        // 1 MiB of output: far more than the pipe buffer, so a writer that is
        // not drained would block forever and never exit.
        let info = rig
            .start("s1", "head -c 1048576 /dev/zero | tr '\\0' x; echo done")
            .await
            .expect("start");
        let (done, _) = rig.until_ended(&info.id).await;
        assert_eq!(done.status, JobStatus::Exited);
        let size = std::fs::metadata(&done.log_path).expect("log").len();
        assert!((4096..4096 + 200).contains(&size), "log is {size} bytes");
        let log = std::fs::read_to_string(&done.log_path).expect("log");
        assert!(log.contains("[output log full at 4096 bytes"), "{log:.80}");
    }

    #[tokio::test]
    async fn reading_walks_the_log_without_repeating() {
        let mut rig = Rig::new();
        let info = rig
            .start(
                "s1",
                "echo first; sleep 0.4; echo second; sleep 0.4; echo third",
            )
            .await
            .expect("start");
        let one = rig
            .manager
            .read_output("s1", &info.id, None, Duration::from_secs(5), None)
            .await
            .expect("read");
        assert_eq!(one.text.trim(), "first");
        assert_eq!(one.info.status, JobStatus::Running);
        let two = rig
            .manager
            .read_output("s1", &info.id, None, Duration::from_secs(5), None)
            .await
            .expect("read");
        assert_eq!(two.text.trim(), "second");
        rig.until_ended(&info.id).await;
        let three = rig
            .manager
            .read_output("s1", &info.id, None, Duration::ZERO, None)
            .await
            .expect("read");
        assert_eq!(three.text.trim(), "third");
        assert_eq!(three.info.status, JobStatus::Exited);
        let empty = rig
            .manager
            .read_output("s1", &info.id, None, Duration::ZERO, None)
            .await
            .expect("read");
        assert_eq!(empty.text, "");
    }

    #[tokio::test]
    async fn tail_returns_the_last_lines_of_the_whole_log() {
        let mut rig = Rig::new();
        let info = rig.start("s1", "seq 1 100").await.expect("start");
        rig.until_ended(&info.id).await;
        let out = rig
            .manager
            .read_output("s1", &info.id, Some(3), Duration::ZERO, None)
            .await
            .expect("read");
        assert_eq!(out.text, "98\n99\n100");
        let after = rig
            .manager
            .read_output("s1", &info.id, None, Duration::ZERO, None)
            .await
            .expect("read");
        assert_eq!(after.text, "", "a tail marks the log as read");
    }

    #[tokio::test]
    async fn a_big_unread_backlog_skips_the_front_and_says_so() {
        let mut rig = Rig::new();
        let info = rig.start("s1", "seq 1 20000").await.expect("start");
        rig.until_ended(&info.id).await;
        let out = rig
            .manager
            .read_output("s1", &info.id, None, Duration::ZERO, None)
            .await
            .expect("read");
        assert!(out.skipped_bytes > 0);
        assert!(out.text.trim_end().ends_with("20000"));
        assert!(out.text.len() as u64 <= MAX_JOB_READ_BYTES);
        let rendered = render_output(&out);
        assert!(
            rendered.contains("older unread output skipped"),
            "{rendered}"
        );
    }

    #[tokio::test]
    async fn a_session_drain_keeps_jobs_alive_until_the_owner_stops_them() {
        let rig = Rig::new();
        let job = rig.start("child", "sleep 600").await.unwrap();
        let pending = rig.manager.wait_session_jobs("child");
        tokio::pin!(pending);
        tokio::select! {
            biased;
            () = &mut pending => panic!("a running job must block the swap"),
            () = rig.manager.wait_session_jobs("other") => {}
        }
        assert_eq!(rig.manager.list("child")[0].status, JobStatus::Running);
        rig.manager
            .kill("child", &job.id, KillReason::User)
            .await
            .unwrap();
        tokio::time::timeout(rb_testing::HANG_LIMIT, pending)
            .await
            .unwrap();
        rig.manager.wait_session_jobs("child").await;
    }

    #[tokio::test]
    async fn a_wait_ends_when_the_job_ends() {
        let rig = Rig::new();
        let info = rig.start("s1", "sleep 0.5").await.expect("start");
        // The wait outlasts the backstop, so a wait that ignored the end
        // fails here instead of returning with the job ended anyway.
        let out = tokio::time::timeout(
            rb_testing::HANG_LIMIT,
            rig.manager
                .read_output("s1", &info.id, None, 2 * rb_testing::HANG_LIMIT, None),
        )
        .await
        .expect("the wait ended with the job")
        .expect("read");
        assert_eq!(out.info.status, JobStatus::Exited);
    }

    #[tokio::test]
    async fn a_cancelled_turn_ends_a_wait() {
        let rig = Rig::new();
        // The job and the wait both outlast the backstop, so a wait that
        // ignored the cancel fails here.
        let info = rig.start("s1", "sleep 600").await.expect("start");
        let cancel = CancellationToken::new();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            canceller.cancel();
        });
        let out = tokio::time::timeout(
            rb_testing::HANG_LIMIT,
            rig.manager.read_output(
                "s1",
                &info.id,
                None,
                2 * rb_testing::HANG_LIMIT,
                Some(&cancel),
            ),
        )
        .await
        .expect("the cancel ended the wait")
        .expect("read");
        assert_eq!(out.info.status, JobStatus::Running);
        rig.manager.shutdown().await;
    }

    #[tokio::test]
    async fn reading_the_end_of_a_job_acknowledges_its_notice() {
        let mut rig = Rig::new();
        let info = rig.start("s1", "echo hi").await.expect("start");
        // A read that waits returns on new output as well as on the end, and
        // `echo` writes before the job is over: read on until the job ends.
        let mut out = None;
        for _ in 0..5 {
            let read = rig
                .manager
                .read_output("s1", &info.id, None, Duration::from_secs(10), None)
                .await
                .expect("read");
            if read.info.status.is_terminal() {
                out = Some(read);
                break;
            }
        }
        let out = out.expect("a read that sees the end");
        assert_eq!(out.info.status, JobStatus::Exited);
        // The notice event may already be queued, but nobody may deliver it.
        assert!(!rig.manager.claim_notice(&info.id));
        let _ = rig.until_ended(&info.id).await;
    }

    #[tokio::test]
    async fn a_notice_is_claimed_by_exactly_one_consumer() {
        let mut rig = Rig::new();
        let info = rig.start("s1", "true").await.expect("start");
        rig.until_ended(&info.id).await;
        assert!(rig.manager.claim_notice(&info.id));
        assert!(!rig.manager.claim_notice(&info.id));
        assert!(!rig.manager.claim_notice("job_nope"));
    }

    #[tokio::test]
    async fn jobs_are_private_to_their_session() {
        let rig = Rig::new();
        let info = rig.start("s1", "sleep 60").await.expect("start");
        let err = rig
            .manager
            .kill("s2", &info.id, KillReason::Model)
            .await
            .expect_err("other session");
        assert!(err.to_string().contains("unknown job"));
        assert!(rig.manager.list("s2").is_empty());
        assert_eq!(rig.manager.list("s1").len(), 1);
        rig.manager.shutdown().await;
    }

    #[tokio::test]
    async fn closing_a_session_stops_its_jobs_and_leaves_the_others() {
        let rig = Rig::new();
        let mine = rig.start("s1", "sleep 100").await.expect("start");
        let other = rig.start("s2", "sleep 100").await.expect("start");
        let mine_pgid = rig
            .manager
            .find("s1", &mine.id)
            .expect("job")
            .control
            .clone();
        let other_pgid = rig
            .manager
            .find("s2", &other.id)
            .expect("job")
            .control
            .clone();
        rig.manager.close_session("s1").await;
        assert!(rig.manager.list("s1").is_empty());
        for _ in 0..50 {
            if !mine_pgid.group_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!mine_pgid.group_alive());
        assert!(other_pgid.group_alive());
        rig.manager.shutdown().await;
        for _ in 0..50 {
            if !other_pgid.group_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !other_pgid.group_alive(),
            "shutdown stops every session's jobs"
        );
    }

    #[tokio::test]
    async fn dropping_the_manager_kills_what_still_runs() {
        let rig = Rig::new();
        let info = rig.start("s1", "sleep 100").await.expect("start");
        let pgid = rig
            .manager
            .find("s1", &info.id)
            .expect("job")
            .control
            .clone();
        let Rig { manager, .. } = rig;
        drop(manager);
        for _ in 0..50 {
            if !pgid.group_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!pgid.group_alive());
    }

    #[tokio::test]
    async fn finished_jobs_are_pruned_past_the_retention_limit() {
        let mut rig = Rig::new();
        let mut ids = Vec::new();
        for _ in 0..(MAX_RETAINED_FINISHED_JOBS + 3) {
            let info = rig.start("s1", "true").await.expect("start");
            rig.until_ended(&info.id).await;
            // Delivered, so nothing holds the job back.
            assert!(rig.manager.claim_notice(&info.id));
            ids.push(info.id);
        }
        let kept: Vec<String> = rig.manager.list("s1").into_iter().map(|j| j.id).collect();
        assert!(kept.len() <= MAX_RETAINED_FINISHED_JOBS, "{}", kept.len());
        assert!(!kept.contains(&ids[0]), "the oldest is gone");
        assert!(kept.contains(ids.last().expect("last")), "the newest stays");
    }

    // Regression: a finished job past the retention limit was dropped even
    // when its notice still waited for delivery, so the model never learned
    // how it ended.
    #[tokio::test]
    async fn a_finished_job_with_an_undelivered_notice_is_not_pruned() {
        let mut rig = Rig::new();
        let mut ids = Vec::new();
        for _ in 0..(MAX_RETAINED_FINISHED_JOBS + 4) {
            let info = rig.start("s1", "true").await.expect("start");
            rig.until_ended(&info.id).await;
            ids.push(info.id);
        }
        let kept: Vec<String> = rig.manager.list("s1").into_iter().map(|j| j.id).collect();
        for id in &ids {
            assert!(kept.contains(id), "{id} was pruned with its notice pending");
            assert!(rig.manager.claim_notice(id), "{id} is still deliverable");
        }
        // Once delivered, the next start prunes down to the limit.
        rig.start("s1", "true").await.expect("start");
        let kept = rig.manager.list("s1").len();
        assert!(kept <= MAX_RETAINED_FINISHED_JOBS + 1, "{kept}");
    }

    // Regression: a turn that outlived its session's close, or the daemon's
    // shutdown, could still start a job that nothing would stop.
    #[tokio::test]
    async fn no_job_starts_for_a_closed_session_until_it_is_reopened() {
        let rig = Rig::new();
        rig.manager.close_session("s1").await;
        let err = rig.start("s1", "sleep 100").await.expect_err("closed");
        assert!(err.to_string().contains("closed"), "{err}");
        assert!(
            rig.start("s2", "true").await.is_ok(),
            "other sessions are fine"
        );
        rig.manager.reopen_session("s1");
        let info = rig.start("s1", "sleep 100").await.expect("reopened");
        assert_eq!(info.status, JobStatus::Running);
        rig.manager.shutdown().await;
    }

    #[tokio::test]
    async fn no_job_starts_or_is_adopted_after_shutdown() {
        let rig = Rig::new();
        rig.manager.shutdown().await;
        let err = rig
            .start("s1", "sleep 100")
            .await
            .expect_err("shutting down");
        assert!(err.to_string().contains("shutting down"), "{err}");

        let mut handle = Exec::local()
            .spawn(shell_spec("sleep 100", rig.dir.path()))
            .await
            .expect("spawn");
        let control = handle.control();
        let (stdout, stderr) = (handle.take_stdout(), handle.take_stderr());
        let adopted = rig.manager.adopt(Adopt {
            session_id: "s1",
            command: "sleep 100",
            cwd: rig.dir.path(),
            log_dir: &rig.dir.path().join("jobs"),
            handle,
            stdout,
            stderr,
            already_written: b"",
        });
        assert!(adopted.is_err(), "no room for a job during shutdown");
        for _ in 0..50 {
            if !control.group_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!control.group_alive(), "the refused command is killed");
    }

    #[tokio::test]
    async fn stopping_the_running_jobs_keeps_them_listed_as_killed() {
        let rig = Rig::new();
        let first = rig.start("s1", "sleep 100").await.expect("start");
        let second = rig.start("s2", "sleep 100").await.expect("start");
        rig.manager.stop_all_running().await;
        for (session, info) in [("s1", &first), ("s2", &second)] {
            let listed = rig.manager.list(session);
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].id, info.id);
            assert_eq!(listed[0].status, JobStatus::Killed);
        }
        assert!(!rig.manager.any_running());
        assert!(
            rig.start("s1", "true").await.is_ok(),
            "the session is still open"
        );
    }

    // The session lives on after an abandoned stop, so the model must hear of
    // it, but an idle session must not be woken for it.
    #[tokio::test]
    async fn an_abandoned_stop_sends_a_notice_that_does_not_wake() {
        let mut rig = Rig::new();
        let info = rig.start("s1", "sleep 100").await.expect("start");
        rig.manager.stop_all_running().await;
        let mut seen = None;
        for _ in 0..4 {
            if let JobEvent::Ended {
                job_id,
                notice,
                wake,
                ..
            } = rig.next().await
            {
                seen = Some((job_id, notice, wake));
                break;
            }
        }
        let (job_id, notice, wake) = seen.expect("a notice for the stopped job");
        assert_eq!(job_id, info.id);
        assert!(!wake, "nobody is watching: queue it, do not start a turn");
        let ContentBlock::JobNotice { status, .. } = notice else {
            panic!("not a job notice");
        };
        assert_eq!(status, JobStatus::Killed);
        assert!(rig.manager.claim_notice(&info.id), "still deliverable");
    }

    #[tokio::test]
    async fn tools_refuse_without_a_registry() {
        let tool = JobOutputTool::new();
        let err = tool
            .run(
                json!({"job_id": "job_x"}),
                &ToolContext::new(Path::new("/")),
            )
            .await
            .into_result()
            .expect_err("no job registry");
        assert!(err.to_string().contains("not available"), "{err}");
        let tool = JobKillTool::new();
        let err = tool
            .run(
                json!({"job_id": "job_x"}),
                &ToolContext::new(Path::new("/")),
            )
            .await
            .into_result()
            .expect_err("no job registry");
        assert!(err.to_string().contains("not available"), "{err}");
    }

    #[tokio::test]
    async fn the_tools_drive_a_job_end_to_end() {
        let rig = Rig::new();
        let mut ctx = ToolContext {
            session_id: "s1".to_string(),
            ..ToolContext::new(rig.dir.path())
        };
        ctx.state.insert(JobsHandle {
            jobs: rig.manager.clone(),
            log_dir: rig.dir.path().join("jobs"),
        });
        let started = start_background("echo ready; sleep 60", &ctx.cwd, &ctx)
            .await
            .expect("start");
        let id = started
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("Started background job "))
            .map(|l| l.trim_end_matches('.').to_string())
            .expect("job id in the result");
        assert!(started.contains("log: "), "{started}");

        let read = JobOutputTool::new()
            .run(json!({"job_id": id, "wait_secs": 5}), &ctx)
            .await
            .into_result()
            .expect("job_output");
        assert!(read.contains("status: running"), "{read}");
        assert!(read.contains("ready"), "{read}");

        let killed = JobKillTool::new()
            .run(json!({"job_id": id}), &ctx)
            .await
            .into_result()
            .expect("job_kill");
        assert!(killed.contains("status: killed"), "{killed}");
        let again = JobKillTool::new()
            .run(json!({"job_id": id}), &ctx)
            .await
            .into_result()
            .expect("job_kill is idempotent");
        assert!(again.contains("status: killed"), "{again}");
    }
}
