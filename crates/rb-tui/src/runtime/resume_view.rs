//! A TUI of an old build hands its view to the new binary after an update.
//!
//! When the daemon comes back from a swap running another build and this
//! client's own binary was replaced on disk (an update installed it), the
//! client saves what the user looks at (the session, the transcript's
//! scroll, the unsent draft), gives the terminal back and execs the new
//! binary with `--resume-view <file>`. The new client opens the session and
//! puts the view back. A client whose binary was not replaced (a self-dev
//! daemon running a workspace build) stays and shows the mismatch.

use super::*;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// What a client hands the binary that replaces it.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ResumeView {
    pub session_id: String,
    /// The daemon reserves input for the instance named by Hello.
    #[serde(default)]
    pub instance: Option<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub usage: rb_client::view::UsageSnapshot,
    #[serde(default)]
    pub workspace_roots: Vec<rb_client::view::WorkspaceRootView>,
    /// A client-only restart keeps the session open in the same daemon.
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub keep_dangerous: bool,
    /// The transcript's scroll offset, rows from the live bottom.
    #[serde(default)]
    pub scroll: u16,
    #[serde(default)]
    pub draft: String,
    #[serde(default)]
    pub cursor: usize,
    /// Commands typed during a turn that still wait for it to end.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_commands: Vec<String>,
}

impl ResumeView {
    /// Read and remove the view a client saved at `path`.
    pub fn take(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        let view = serde_json::from_slice(&bytes)?;
        std::fs::remove_file(path)?;
        Ok(view)
    }

    /// Write a new file at `path`: never one that exists, a link a local
    /// user planted included.
    fn save(&self, path: &Path) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        if let Err(error) = serde_json::to_writer(&mut file, self) {
            let _ = std::fs::remove_file(path);
            return Err(error.into());
        }
        Ok(())
    }
}

/// The path of this process's binary when an update replaced it on disk: the
/// kernel names the running image `<path> (deleted)` once a rename put a new
/// file at its path. `None` when the binary on disk is still this one.
pub(crate) fn replaced_executable() -> Option<PathBuf> {
    replaced_of(&std::fs::read_link("/proc/self/exe").ok()?)
}

/// Where a saved view goes: the user's runtime dir, which only the user can
/// write, or the temp dir.
fn view_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

fn replaced_of(image: &Path) -> Option<PathBuf> {
    let live = image.as_os_str().as_bytes().strip_suffix(b" (deleted)")?;
    let live = PathBuf::from(std::ffi::OsStr::from_bytes(live));
    live.is_file().then_some(live)
}

impl TuiRuntime {
    /// Put back the view a client of another build saved before it started
    /// this one.
    pub(super) fn apply_resume_view(&mut self, view: ResumeView) {
        if self.snapshot.session_id.as_deref() != Some(view.session_id.as_str()) {
            return;
        }
        if view.scroll > 0 {
            self.surface
                .scroll_offsets
                .insert("transcript".into(), view.scroll);
        }
        if self.surface.input.text.is_empty() && !view.draft.is_empty() {
            self.surface.input.cursor = view.cursor.min(view.draft.len());
            self.surface.input.text = view.draft;
        }
        self.surface
            .deferred_commands
            .extend(view.deferred_commands);
    }

    pub(super) async fn resume_live(&mut self, view: &ResumeView) -> Result<()> {
        let events = tokio::time::timeout(
            Duration::from_secs(15),
            self.client.subscribe(&view.session_id, None),
        )
        .await
        .map_err(|_| anyhow!("timed out reattaching to session {}", view.session_id))??;
        let mode = events
            .iter()
            .find_map(|event| match event {
                ServerEvent::Subscribed {
                    session_id,
                    permission_mode,
                    is_input_owner: true,
                    ..
                } if session_id == &view.session_id => permission_mode.as_deref(),
                _ => None,
            })
            .ok_or_else(|| anyhow!("could not reattach to session {}", view.session_id))?;
        anyhow::ensure!(
            view.keep_dangerous || mode != "dangerous",
            "the session switched to dangerous mode while restarting"
        );
        self.snapshot.session_id = Some(view.session_id.clone());
        self.snapshot.working_dir = view.working_dir.clone();
        self.snapshot.model.context_window = view.context_window;
        self.snapshot.usage = view.usage.clone();
        self.snapshot.workspace_roots = view.workspace_roots.clone();
        self.unlock = view.keep_dangerous;
        for event in events {
            reduce_server_event(&mut self.snapshot, &mut self.diagnostics, event)?;
        }
        // A live subscription lacks the session-open command roster.
        // Ask the new build for its commands and the daemon's spend ledger.
        for request in [
            ClientRequest::ListCommands {
                session_id: view.session_id.clone(),
            },
            ClientRequest::CostReport {
                session_id: view.session_id.clone(),
            },
        ] {
            self.client.send(request).await?;
        }
        self.surface
            .input
            .history
            .load_from_transcript(&self.snapshot.transcript.messages);
        Ok(())
    }

    /// The resume file carries only the visible draft text. A submission
    /// can still belong to a different session or a child view.
    pub(super) fn check_restart_input(&self) -> Result<()> {
        if let Some(pending) = self.surface.pending_submissions.first() {
            let session = &pending.session_id;
            if pending.rejected {
                anyhow::bail!("return to {session} to recover the rejected draft before /restart");
            }
            if self.snapshot.session_id.as_ref() == Some(session) {
                anyhow::bail!(
                    "wait for acknowledgement in {session} or reconnect to retry before /restart"
                );
            }
            anyhow::bail!(
                "message awaiting acknowledgement in {session}. Return there to retry before /restart"
            );
        }
        anyhow::ensure!(
            !self.has_unsent_images(),
            "send or remove pending images first"
        );
        Ok(())
    }

    pub(super) async fn restart_client(&mut self, action: &str) -> Result<()> {
        use std::os::fd::AsRawFd;
        let image = self.client.peer_image().ok_or_else(|| {
            anyhow!("restart needs access to the local daemon executable through /proc")
        })?;
        let program = PathBuf::from(format!("/proc/self/fd/{}", image.as_raw_fd()));
        anyhow::ensure!(
            self.link_connected() && self.snapshot.observation.is_none(),
            "return to the connected parent session first"
        );
        self.check_restart_input()?;
        let id = self
            .snapshot
            .session_id
            .clone()
            .ok_or_else(|| anyhow!("no open session"))?;
        anyhow::ensure!(
            !self.is_agent_running()
                && self.snapshot.approval.batch.is_empty()
                && self.snapshot.questions.is_empty()
                && self.snapshot.queued_messages.is_empty(),
            "wait for this turn and pending input to finish before /restart"
        );
        // The daemon can be a different build at a different location, even
        // if the installed client is unchanged. Verify the pinned image
        // against the handshake before giving up the terminal.
        let output = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::process::Command::new(&program)
                .arg("--restart-probe")
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        let version = self
            .client
            .daemon_version()
            .ok_or_else(|| anyhow!("unknown server build"))?;
        anyhow::ensure!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).trim()
                    == format!("rustbucket-tui {version}"),
            "the daemon build could not confirm support for client restart"
        );
        // A Lua action may be stale. Never elevate permissions from the
        // action, and require the daemon to confirm a downgrade before exec.
        let keep = tokio::time::timeout(Duration::from_secs(3), async {
            check_idle(self.client.as_ref(), &id).await?;
            check_restart_mode(self.client.as_ref(), &id, action).await
        })
        .await??;
        self.replace_client(program, id, Some(keep)).await
    }

    /// After a reconnect to a daemon of another build: when an update
    /// replaced this client's binary, start the new one in its place with
    /// the view as it is. Returns only when it does not (nothing replaced,
    /// no session); an exec that fails ends the process with a hint.
    pub(super) async fn reexec_if_replaced(&mut self) {
        if self.snapshot.connection.build_mismatch.is_none() || self.check_restart_input().is_err()
        {
            return;
        }
        let (Some(program), Some(session_id)) =
            (replaced_executable(), self.snapshot.session_id.clone())
        else {
            return;
        };
        if let Err(error) = self.replace_client(program, session_id, None).await {
            tracing::warn!(%error, "staying on this build");
        }
    }

    async fn replace_client(
        &self,
        program: PathBuf,
        session_id: String,
        restart: Option<bool>,
    ) -> Result<()> {
        let view = ResumeView {
            session_id: session_id.clone(),
            instance: Some(rb_client::client::process_instance().to_owned()),
            working_dir: self.snapshot.working_dir.clone(),
            context_window: self.snapshot.model.context_window,
            usage: self.snapshot.usage.clone(),
            workspace_roots: self.snapshot.workspace_roots.clone(),
            live: restart.is_some(),
            keep_dangerous: restart == Some(true),
            scroll: self
                .surface
                .scroll_offsets
                .get("transcript")
                .copied()
                .unwrap_or(0),
            draft: self.surface.input.text.clone(),
            cursor: self.surface.input.cursor,
            deferred_commands: self.surface.deferred_commands.clone(),
        };
        let file = view_dir().join(format!(
            "rustbucket-view-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        view.save(&file)?;
        tracing::info!(program = %program.display(), "restarting this client");
        // The exec closes this connection. The daemon keeps the session for
        // this process, which comes back on a new one, instead of ending it
        // with the connection.
        let returning = self.client.request(ClientRequest::Returning);
        if !matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), returning).await,
            Ok(Ok(_))
        ) {
            let _ = std::fs::remove_file(&file);
            anyhow::bail!("the daemon did not acknowledge the return request");
        }
        crate::terminal::restore();
        let mut command = std::process::Command::new(&program);
        command
            .arg(format!("--resume={session_id}"))
            .arg("--resume-view")
            .arg(&file);
        for dir in &self.plugin_dirs {
            command.arg("--plugin-dir").arg(dir);
        }
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        let _ = std::fs::remove_file(&file);
        eprintln!(
            "rustbucket: could not start the client {}: {error}. To resume:\n{}",
            program.display(),
            super::lifecycle::resume_command(&session_id)
        );
        std::process::exit(1);
    }
}

// A full subscription reads the transcript under the turn lock. Starting
// one while the model is waiting for our input could strand the new UI.
async fn check_idle(client: &dyn DaemonLink, id: &str) -> Result<()> {
    let status = client
        .request(ClientRequest::GetSessionStatus {
            session_id: id.into(),
        })
        .await?;
    for event in status {
        if let ServerEvent::SessionStatus {
            session_id,
            live: true,
            busy,
            turn,
            work,
            ..
        } = event
            && session_id == id
        {
            anyhow::ensure!(
                !turn && !busy && work.agents == 0,
                "wait for the session’s active work to finish before /restart"
            );
            return Ok(());
        }
    }
    anyhow::bail!("could not verify that the session is idle")
}

async fn check_restart_mode(client: &dyn DaemonLink, id: &str, action: &str) -> Result<bool> {
    let listed = client
        .request(ClientRequest::ListPermissionModes {
            session_id: id.to_owned(),
            picker_id: None,
        })
        .await?;
    let current = listed
        .iter()
        .find_map(|event| match event {
            ServerEvent::PermissionModeList { current, .. } => Some(current.as_str()),
            _ => None,
        })
        .ok_or_else(|| {
            anyhow!("only the input owner may restart after verifying the session mode")
        })?;
    if current != "dangerous" {
        return Ok(false);
    }
    if action == "restart_client.keep" {
        return Ok(true);
    }
    anyhow::ensure!(
        action == "restart_client.regular",
        "mode changed, run /restart again"
    );
    let changed = client
        .request(ClientRequest::SetPermissionMode {
            session_id: id.to_owned(),
            mode: "regular".into(),
        })
        .await?;
    anyhow::ensure!(
        changed.iter().any(|event| matches!(event,
            ServerEvent::PermissionModeChanged { session_id: Some(session), mode, .. }
                if session == id && mode == "regular"
        )),
        "the daemon did not confirm regular mode"
    );
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_live_restart_reattaches_without_reopening_and_refreshes_commands() {
        let (client, mut daemon) = rb_client::link::memory_link("build");
        let mut runtime = super::super::tests::make_runtime_with_client(client);
        let view = ResumeView {
            session_id: "live".into(),
            live: true,
            working_dir: Some("/project".into()),
            context_window: Some(20000),
            usage: rb_client::view::UsageSnapshot {
                last_context_tokens: 3000,
                ..Default::default()
            },
            draft: "still typing".into(),
            cursor: 5,
            scroll: 7,
            ..Default::default()
        };
        let reply = async {
            let (id, req) = daemon.next_request().await.unwrap();
            assert!(
                matches!(req, ClientRequest::Subscribe { session_id, from_seq: None } if session_id == "live")
            );
            daemon.reply(
                id,
                vec![ServerEvent::Subscribed {
                    session_id: "live".into(),
                    permission_mode: Some("regular".into()),
                    mode_stamp: None,
                    is_input_owner: true,
                    provider: Some("test".into()),
                    model: Some("test-model".into()),
                    reasoning_effort: None,
                    earlier: 0,
                    replayed: false,
                    transcript: vec![],
                    last_seq: 10,
                    plugins: None,
                    project: None,
                }],
            );
        };
        let (result, ()) = tokio::join!(runtime.resume_live(&view), reply);
        result.unwrap();
        runtime.apply_resume_view(view);
        assert_eq!(runtime.snapshot.working_dir.as_deref(), Some("/project"));
        assert_eq!(runtime.snapshot.model.context_window, Some(20000));
        assert_eq!(runtime.snapshot.usage.last_context_tokens, 3000);
        assert_eq!(runtime.surface.input.text, "still typing");
        assert_eq!(runtime.surface.input.cursor, 5);
        assert_eq!(runtime.surface.scroll_offsets["transcript"], 7);
        for name in ["ListCommands", "CostReport"] {
            let (_, req) = tokio::time::timeout(Duration::from_secs(3), daemon.next_request())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::to_value(req).unwrap()[name]["session_id"],
                "live"
            );
        }
    }

    #[tokio::test]
    async fn restart_checks_daemon_work_even_when_the_ui_looks_idle() {
        for (turn, busy) in [(false, false), (true, false), (false, true)] {
            let (client, mut daemon) = rb_client::link::memory_link("build");
            let answer = async {
                let (id, req) = daemon.next_request().await.unwrap();
                assert!(
                    matches!(req, ClientRequest::GetSessionStatus { session_id } if session_id == "s")
                );
                daemon.reply(
                    id,
                    vec![ServerEvent::SessionStatus {
                        session_id: "s".into(),
                        live: true,
                        held: true,
                        clients: 1,
                        busy,
                        turn,
                        work: Default::default(),
                    }],
                );
            };
            let (result, ()) = tokio::join!(check_idle(&client, "s"), answer);
            assert_eq!(result.is_ok(), !turn && !busy);
        }
    }

    #[tokio::test]
    async fn restart_only_keeps_dangerous_with_consent_and_checks_the_downgrade() {
        for (mode, action, confirm, expected) in [
            ("regular", "restart_client", false, Some(false)),
            ("regular", "restart_client.keep", false, Some(false)),
            ("dangerous", "restart_client", false, None),
            ("dangerous", "restart_client.keep", false, Some(true)),
            ("dangerous", "restart_client.regular", true, Some(false)),
            ("dangerous", "restart_client.regular", false, None),
        ] {
            let (client, mut daemon) = rb_client::link::memory_link("build");
            let answer = async {
                let (id, req) = daemon.next_request().await.unwrap();
                assert!(
                    matches!(req, ClientRequest::ListPermissionModes {session_id, ..} if session_id == "session")
                );
                daemon.reply(
                    id,
                    vec![ServerEvent::PermissionModeList {
                        current: mode.into(),
                        modes: vec![],
                        picker_id: None,
                    }],
                );
                if action == "restart_client.regular" {
                    let (id, req) = daemon.next_request().await.unwrap();
                    assert!(
                        matches!(req, ClientRequest::SetPermissionMode {session_id, mode} if session_id == "session" && mode == "regular")
                    );
                    let reply = confirm.then(|| ServerEvent::PermissionModeChanged {
                        session_id: Some("session".into()),
                        mode: "regular".into(),
                        mode_stamp: None,
                    });
                    daemon.reply(id, reply.into_iter().collect());
                }
            };
            let (result, ()) = tokio::join!(check_restart_mode(&client, "session", action), answer);
            assert_eq!(result.ok(), expected, "{mode} {action}");
        }
    }

    #[test]
    fn only_a_binary_replaced_on_disk_counts() {
        let dir = tempfile::TempDir::new().unwrap();
        let dir = dir.path();
        let live = dir.join("rustbucket");
        std::fs::write(&live, b"new build").unwrap();
        let mut deleted = live.clone().into_os_string();
        deleted.push(" (deleted)");
        assert_eq!(replaced_of(Path::new(&deleted)), Some(live.clone()));
        assert_eq!(replaced_of(&live), None, "the image on disk is this one");
        let gone = dir.join("gone (deleted)");
        assert_eq!(replaced_of(&gone), None, "nothing at the path");
    }

    // A local user who plants a link at the path never gets the view, or a
    // file of the owner's overwritten through it.
    #[test]
    fn a_view_is_saved_only_to_a_new_file_and_read_once() {
        let dir = tempfile::TempDir::new().unwrap();
        let dir = dir.path();
        let target = dir.join("target");
        std::fs::write(&target, b"the owner's file").unwrap();
        let planted = dir.join("planted.json");
        std::os::unix::fs::symlink(&target, &planted).unwrap();
        let view = ResumeView {
            session_id: "s".into(),
            draft: "half a thought".into(),
            context_window: Some(12000),
            usage: rb_client::view::UsageSnapshot {
                last_context_tokens: 2048,
                ..Default::default()
            },
            live: true,
            ..ResumeView::default()
        };
        assert!(view.save(&planted).is_err());
        assert!(ResumeView::take(&target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"the owner's file");
        let path = dir.join("view.json");
        view.save(&path).unwrap();
        assert_eq!(
            serde_json::to_value(ResumeView::take(&path).unwrap()).unwrap(),
            serde_json::to_value(view).unwrap()
        );
        assert!(!path.exists());
    }
}
