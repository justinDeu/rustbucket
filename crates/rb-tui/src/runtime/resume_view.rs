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
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResumeView {
    pub session_id: String,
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
        let _ = std::fs::remove_file(path);
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Write a new file at `path`: never one that exists, a link a local
    /// user planted included.
    fn save(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(&serde_json::to_vec(self)?)?;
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

    /// After a reconnect to a daemon of another build: when an update
    /// replaced this client's binary, start the new one in its place with
    /// the view as it is. Returns only when it does not (nothing replaced,
    /// no session); an exec that fails ends the process with a hint.
    pub(super) async fn reexec_if_replaced(&mut self) {
        if self.snapshot.connection.build_mismatch.is_none() {
            return;
        }
        let (Some(program), Some(session_id)) =
            (replaced_executable(), self.snapshot.session_id.clone())
        else {
            return;
        };
        let view = ResumeView {
            session_id: session_id.clone(),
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
        if let Err(error) = view.save(&file) {
            tracing::warn!(%error, "the view was not saved; staying on this build");
            return;
        }
        tracing::info!(program = %program.display(), "an update replaced this client; starting it");
        // The exec closes this connection. The daemon keeps the session for
        // this process, which comes back on a new one, instead of ending it
        // with the connection.
        let returning = self.client.request(ClientRequest::Returning);
        if !matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), returning).await,
            Ok(Ok(_))
        ) {
            tracing::warn!("the daemon did not hear that this client comes back");
        }
        crate::terminal::restore();
        let mut command = std::process::Command::new(&program);
        command
            .arg("--resume")
            .arg(&session_id)
            .arg("--resume-view")
            .arg(&file);
        for dir in &self.plugin_dirs {
            command.arg("--plugin-dir").arg(dir);
        }
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        let _ = std::fs::remove_file(&file);
        eprintln!(
            "rustbucket: could not start the updated client {}: {error}. Run `rustbucket --resume {session_id}`.",
            program.display()
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            ..ResumeView::default()
        };
        assert!(view.save(&planted).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"the owner's file");
        let path = dir.join("view.json");
        view.save(&path).unwrap();
        assert_eq!(ResumeView::take(&path).unwrap(), view);
        assert!(!path.exists());
    }
}
