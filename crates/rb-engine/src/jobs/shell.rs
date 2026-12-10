use crate::*;
use rb_ipc::JobInfo;
use rb_schema::hook::NoteSpec;
use rb_tools::Tool;
use rb_tools::jobs::{JobEvent, JobKillTool, JobOutputTool, JobsHandle, KillReason};

/// The job tools of a top-level session, in name order. They read the job
/// registry from the call's state ([`Engine::jobs_handle`]), so a session
/// without one is told the tools are not available to it.
pub(crate) fn job_tools() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(JobKillTool::new()), Arc::new(JobOutputTool::new())]
}

impl Engine {
    /// The registry of background jobs and the directory of the session's
    /// job logs, for the state of a lead run's calls. Starts the event pump
    /// the first time, which is why a run asks for it instead of
    /// `Engine::new` doing it: the pump needs the `Arc`. A job's end reaches
    /// the model as a note in the session's queue.
    pub(crate) fn jobs_handle(self: &Arc<Self>, log_dir: std::path::PathBuf) -> JobsHandle {
        self.ensure_job_pump();
        JobsHandle {
            jobs: self.jobs.clone(),
            log_dir,
        }
    }

    /// Turn the manager's events into what clients and sessions see: a
    /// `JobUpdated` on the owning session's bus, and a wake for a job whose
    /// end the model has not heard of. A no-op after the first call.
    fn ensure_job_pump(self: &Arc<Self>) {
        let Some(mut events) = self.jobs.take_events() else {
            return;
        };
        let app = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let Some(app) = app.upgrade() else {
                    break;
                };
                match event {
                    JobEvent::Changed { session_id, job } => {
                        let running = job.status == rb_ipc::JobStatus::Running;
                        if let Some(bus) = app.get_bus(&session_id).await {
                            bus.send(ServerEvent::JobUpdated {
                                session_id: session_id.clone(),
                                job,
                            });
                        }
                        // A turn that outlived its clients started it.
                        if running && app.client_count() == 0 {
                            app.stop_jobs_if_abandoned();
                        }
                    }
                    JobEvent::Ended {
                        session_id,
                        job_id,
                        notice,
                        wake,
                        delivery,
                    } => {
                        let Some(text) = rb_providers::model_text::job_notice(&notice) else {
                            continue;
                        };
                        // The running turn takes it with its next request, or
                        // an idle session is woken with it (unless nobody is
                        // there to see the turn). A tool result that already
                        // reported the end acknowledges it, and then it is
                        // not delivered. The output is the command's, not
                        // the harness's: it is marked untrusted.
                        let spec = NoteSpec::new(format!("job.{}", note_name(&job_id)), text)
                            .kind("job")
                            .untrusted();
                        let (looks, takes) = (app.jobs.clone(), app.jobs.clone());
                        let job = job_id.clone();
                        let claim = rb_agent::inject::Claim::new(
                            move || looks.notice_pending(&job),
                            move || takes.claim_notice(&job_id),
                        );
                        // Waking an idle session runs a whole turn. Detached,
                        // so the next event does not wait for it.
                        tokio::spawn(async move {
                            let _delivery = delivery;
                            app.queue_core_note(session_id, spec, wake, Some(claim))
                                .await;
                        });
                    }
                }
            }
        });
    }

    /// Test-only: start `command` as a background job of `session_id`, as
    /// the shell tool would, for tests outside this crate.
    #[doc(hidden)]
    pub async fn start_job_for_test(
        &self,
        session_id: &str,
        command: &str,
        cwd: &std::path::Path,
    ) -> Result<JobInfo> {
        self.jobs
            .start(rb_tools::jobs::StartJob {
                exec: &rb_tools::exec::Exec::local(),
                session_id,
                command,
                cwd,
                log_dir: &cwd.join("jobs"),
            })
            .await
    }

    /// The session's jobs, for a client that asks or attaches.
    pub fn job_snapshot(&self, session_id: &str) -> Vec<JobInfo> {
        self.jobs.list(session_id)
    }

    /// Stop a job at the user's request. The new state reaches clients as a
    /// `JobUpdated`, and the model hears of it with a notice.
    pub async fn kill_job(&self, session_id: &str, job_id: &str) -> Result<Vec<ServerEvent>> {
        self.jobs.kill(session_id, job_id, KillReason::User).await?;
        Ok(Vec::new())
    }

    /// Stop the session's jobs and drop what is queued about them. Called
    /// when the session closes.
    pub(crate) async fn teardown_session_jobs(&self, session_id: &str) {
        self.jobs.close_session(session_id).await;
        self.inject_queue(session_id)
            .remove(|note| note.key.starts_with("core.job."));
    }

    /// A resumed session may start jobs again, after a close.
    pub(crate) fn reopen_session_jobs(&self, session_id: &str) {
        self.jobs.reopen_session(session_id);
    }

    /// Jobs belong to the people using the daemon. When the last client
    /// connection is gone, running jobs stop after a grace period that lets a
    /// client that dropped and reconnects keep them. A dev server started in
    /// a terminal does not outlive it, and no job ends in an unattended turn
    /// that stops on a prompt nobody sees. What a client watches does not
    /// count: a client that moves to another session leaves its jobs running,
    /// to build while the person does something else.
    ///
    /// The sessions stay open, so each stopped job leaves a notice that the
    /// model reads with its next turn.
    pub(crate) fn stop_jobs_if_abandoned(self: &Arc<Self>) {
        if !self.jobs.any_running() {
            return;
        }
        let app = self.clone();
        let grace = std::time::Duration::from_millis(
            self.job_detach_grace_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            if app.client_count() == 0 {
                tracing::info!("no client connected: stopping the background jobs");
                app.jobs.stop_all_running().await;
            }
        });
    }

    /// Count a client connection for as long as the guard lives. The last
    /// guard to drop starts the clock on the daemon's jobs.
    pub fn register_client(self: &Arc<Self>) -> ClientGuard {
        self.adopt_vm_watch();
        self.clients
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ClientGuard { app: self.clone() }
    }

    fn client_count(&self) -> usize {
        self.clients.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Shortens the wait before an abandoned daemon stops its jobs, for the
    /// daemon crate's tests. Always compiled: `cfg(test)` of this crate is off
    /// when another crate builds its own tests.
    #[doc(hidden)]
    pub fn set_job_detach_grace(&self, grace: std::time::Duration) {
        self.job_detach_grace_ms.store(
            grace.as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Stop every job. Called when the daemon shuts down.
    pub async fn shutdown_jobs(&self) {
        self.development.shutdown().await;
        self.jobs.shutdown().await;
    }
}

/// A connected client. See [`Engine::register_client`].
pub struct ClientGuard {
    app: Arc<Engine>,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        let left = self
            .app
            .clients
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        if left == 1 {
            self.app.stop_jobs_if_abandoned();
        }
    }
}

/// An id as the name part of a note key: the characters the key rule
/// allows, the rest replaced.
pub(crate) fn note_name(id: &str) -> String {
    id.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(56)
        .collect()
}
