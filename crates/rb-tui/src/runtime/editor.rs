//! `$EDITOR` from inside the TUI: the plan on an approval card, the argument
//! an approval lets the user edit, the feedback on a plan, and the input box.
//!
//! The editor takes the terminal over, so the TUI first gives it back
//! (alternate screen, raw mode, bracketed paste, mouse reporting) and takes
//! it again afterwards, then repaints everything. The input events stop
//! being read while the editor runs, or the TUI would take keystrokes meant
//! for it.

use super::*;
use std::io::Write;
use std::path::{Path, PathBuf};

/// What the user is editing, so the answer goes back to the right place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EditorJob {
    /// The editable argument of the first approval on the card.
    ApprovalInput,
    /// The feedback on a plan being sent back for more planning.
    ApprovalFeedback,
    /// The input box.
    Input,
    /// A file on disk, opened where it is: no copy is made and nothing comes
    /// back but whether the editor ended well (`rb.ui.edit_file`).
    File(PathBuf),
    /// Not an edit: the `suspend` action stops the process, which needs the
    /// same hand-over of the terminal and the event stream.
    Suspend,
}

/// The program that edits: `$VISUAL`, then `$EDITOR`, then `vi`. It may carry
/// arguments (`code --wait`), so the shell runs it, the way git does.
pub(crate) fn editor_command(visual: Option<String>, editor: Option<String>) -> String {
    [visual, editor]
        .into_iter()
        .flatten()
        .find(|command| !command.trim().is_empty())
        .unwrap_or_else(|| "vi".to_string())
}

pub(crate) fn editor_from_env() -> String {
    editor_command(std::env::var("VISUAL").ok(), std::env::var("EDITOR").ok())
}

/// Open `initial` in `editor` and return what the file holds when it exits.
/// `None` when the editor failed or was told to quit without success: the
/// user did not finish an edit, and nothing should change. `extension` names
/// the temp file, so the editor picks a mode for it.
///
/// An editor ends the file with a newline. One the text did not have is
/// dropped, so a one-line command stays one line.
pub(crate) fn edit_text(
    editor: &str,
    initial: &str,
    extension: &str,
) -> std::io::Result<Option<String>> {
    let path = temp_path(extension);
    write_private(&path, initial)?;
    let outcome = run_editor(editor, &path);
    let text = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    if !outcome? {
        return Ok(None);
    }
    let mut text = text?;
    if !initial.ends_with('\n') && text.ends_with('\n') {
        text.pop();
    }
    Ok(Some(text))
}

fn temp_path(extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!("rb-edit-{}.{extension}", uuid::Uuid::new_v4()))
}

/// A new file only the user can read: the text may be a plan or a command.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(text.as_bytes())
}

/// Run `editor` on `path` through the shell and say whether it succeeded.
fn run_editor(editor: &str, path: &Path) -> std::io::Result<bool> {
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$@\""))
        .arg("sh")
        .arg(path)
        .status()?;
    Ok(status.success())
}

impl TuiRuntime {
    /// Ask the loop to run `job` as soon as it is back at its top: the
    /// editor needs the terminal and the event stream, which the loop owns.
    pub(crate) fn request_editor(&mut self, job: EditorJob) {
        self.pending_editor = Some(job);
    }

    /// The text `job` edits, and the extension its file gets.
    fn editor_input(&self, job: &EditorJob) -> Option<(String, &'static str)> {
        match job {
            EditorJob::ApprovalInput => {
                let item = self.snapshot.approval.batch.first()?;
                let field = item.editable.as_deref()?;
                let text = item.args.get(field)?.as_str()?.to_string();
                Some((text, extension_of(&item.tool_name)))
            }
            EditorJob::ApprovalFeedback => Some((
                self.surface.approval_feedback.clone().unwrap_or_default(),
                "md",
            )),
            EditorJob::Input => Some((self.surface.input.text.clone(), "md")),
            EditorJob::File(_) | EditorJob::Suspend => None,
        }
    }

    /// Run the editor `job` asked for, with the terminal handed over, and
    /// apply what comes back. The loop repaints everything afterwards.
    pub(crate) async fn run_editor_job(
        &mut self,
        job: EditorJob,
        terminal: &mut ratatui::DefaultTerminal,
    ) {
        if job == EditorJob::Suspend {
            let suspended = terminal::suspend();
            // SAFETY: raising a signal on the calling process has no memory
            // effects. SIGTSTP stops the process until the shell sends SIGCONT.
            unsafe {
                libc::raise(libc::SIGTSTP);
            }
            terminal::resume(suspended);
            let _ = terminal.clear();
            return;
        }
        if let EditorJob::File(path) = &job {
            // The file is edited where it is: no copy is made, and the TUI
            // never writes to it.
            let editor = editor_from_env();
            let to_edit = path.clone();
            let suspended = terminal::suspend();
            let outcome = tokio::task::spawn_blocking(move || run_editor(&editor, &to_edit))
                .await
                .unwrap_or_else(|err| Err(std::io::Error::other(err)));
            terminal::resume(suspended);
            let _ = terminal.clear();
            match outcome {
                Ok(true) => self.config_file_edited(path),
                Ok(false) => {
                    self.snapshot.daemon.status = "editor closed without saving".to_string();
                }
                Err(err) => self.snapshot.daemon.status = format!("cannot run the editor: {err}"),
            }
            return;
        }
        let Some((text, extension)) = self.editor_input(&job) else {
            self.snapshot.daemon.status = "nothing to edit here".to_string();
            return;
        };
        let editor = editor_from_env();
        let suspended = terminal::suspend();
        let edited = tokio::task::spawn_blocking(move || edit_text(&editor, &text, extension))
            .await
            .unwrap_or_else(|err| Err(std::io::Error::other(err)));
        terminal::resume(suspended);
        let _ = terminal.clear();
        self.finish_editor(job, edited);
    }

    /// The editor left `path` in place. When that is the user's config
    /// `init.lua`, say how the change reaches the running program: the
    /// daemon's sessions take it on `/reload`, the UI's own half needs a
    /// restart. Nothing reloads on its own, and the file was never written
    /// by this program.
    pub(crate) fn config_file_edited(&mut self, path: &Path) {
        if *path != self.config_dir.join("init.lua") {
            return;
        }
        self.host_notice(super::lua_ui::HostNotice::notify(crate::lua::Toast {
            text: "init.lua edited. /reload applies it to sessions; the UI's own config needs a \
                   restart"
                .to_string(),
            level: crate::lua::ToastLevel::Info,
            timeout_ms: Some(8000),
            desktop: false,
            source: "ui".into(),
        }));
    }

    /// Apply the result of an editor run to what `job` was editing.
    pub(crate) fn finish_editor(
        &mut self,
        job: EditorJob,
        edited: std::io::Result<Option<String>>,
    ) {
        let text = match edited {
            Ok(Some(text)) => text,
            Ok(None) => {
                self.snapshot.daemon.status = "editor closed without saving".to_string();
                return;
            }
            Err(err) => {
                self.snapshot.daemon.status = format!("cannot run the editor: {err}");
                return;
            }
        };
        match job {
            EditorJob::ApprovalInput => {
                let Some(item) = self.snapshot.approval.batch.first_mut() else {
                    return;
                };
                let Some(field) = item.editable.clone() else {
                    return;
                };
                if item.args.get(&field).and_then(|v| v.as_str()) == Some(text.as_str()) {
                    return;
                }
                item.args[&field] = serde_json::Value::String(text);
                item.edited = true;
                // The daemon preview described the original arguments only.
                item.grants = None;
                self.snapshot.daemon.status = format!("edited {field}: it runs as you wrote it");
            }
            EditorJob::ApprovalFeedback => {
                self.surface.approval_feedback = Some(text);
            }
            EditorJob::Input => {
                self.surface.input.cursor = text.len();
                self.surface.input.text = text;
            }
            // A file edit applies itself: `run_editor_job` already said what
            // the user needs to know.
            EditorJob::File(_) | EditorJob::Suspend => {}
        }
    }
}

/// The file extension an editor gets for the argument of `tool`.
fn extension_of(tool: &str) -> &'static str {
    match tool {
        "shell" => "sh",
        "exit_plan" => "md",
        _ => "txt",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An editor that rewrites the file it is given. The script is the
    /// editor, so the shell command is its path.
    fn fake_editor(dir: &Path, body: &str) -> String {
        let script = dir.join("fake-editor.sh");
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        script.to_string_lossy().into_owned()
    }

    #[test]
    fn visual_wins_over_editor_and_vi_is_the_last_resort() {
        let some = |s: &str| Some(s.to_string());
        assert_eq!(editor_command(some("nvim"), some("nano")), "nvim");
        assert_eq!(editor_command(None, some("nano")), "nano");
        assert_eq!(editor_command(some("  "), some("nano")), "nano");
        assert_eq!(editor_command(None, None), "vi");
    }

    #[test]
    fn an_editor_that_rewrites_the_file_returns_the_new_text() {
        let dir = tempfile::tempdir().unwrap();
        let editor = fake_editor(dir.path(), r#"printf 'echo edited\n' > "$1""#);
        let out = edit_text(&editor, "echo original", "sh").unwrap();
        // The newline the editor wrote is not part of a one-line command.
        assert_eq!(out.as_deref(), Some("echo edited"));
    }

    #[test]
    fn the_editor_sees_the_initial_text_and_arguments_in_its_command_work() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("seen.txt");
        let editor = fake_editor(
            dir.path(),
            // The file is the last argument, after the `--wait` of the command.
            &format!(r#"for f; do :; done; cat "$f" > {seen:?}; printf 'x' >> "$f""#),
        );
        let out = edit_text(&format!("{editor} --wait"), "line one\nline two\n", "md").unwrap();
        assert_eq!(out.as_deref(), Some("line one\nline two\nx"));
        assert_eq!(
            std::fs::read_to_string(seen).unwrap(),
            "line one\nline two\n"
        );
    }

    #[test]
    fn an_editor_that_fails_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let editor = fake_editor(dir.path(), r#"printf 'half' > "$1"; exit 1"#);
        assert_eq!(edit_text(&editor, "keep me", "txt").unwrap(), None);
    }

    #[test]
    fn the_temp_file_is_private_and_gone_afterwards() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("path.txt");
        let editor = fake_editor(
            dir.path(),
            &format!(r#"echo "$1" > {record:?}; stat -c %a "$1" >> {record:?}"#),
        );
        edit_text(&editor, "x", "txt").unwrap();
        let lines = std::fs::read_to_string(&record).unwrap();
        let mut lines = lines.lines();
        let file = lines.next().unwrap();
        assert_eq!(lines.next(), Some("600"));
        assert!(!Path::new(file).exists());
    }

    #[test]
    fn a_file_job_edits_the_path_it_is_given_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::create_dir(&config).unwrap();
        let init = config.join("init.lua");
        std::fs::write(&init, "-- before\n").unwrap();
        // The command may carry arguments (`code --wait`); the file is the
        // last one, as for a text edit.
        let editor = fake_editor(
            dir.path(),
            r#"for f; do :; done; printf '%s\n' '-- after' > "$f""#,
        );
        let edited = run_editor(&format!("{editor} --wait"), &init).unwrap();
        assert!(edited);
        // No temp copy: the file itself holds what the editor wrote.
        assert_eq!(std::fs::read_to_string(&init).unwrap(), "-- after\n");
        assert_eq!(
            std::fs::read_dir(&config).unwrap().count(),
            1,
            "nothing beside the file"
        );
    }

    #[test]
    fn a_file_job_whose_editor_fails_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        std::fs::write(&init, "-- before\n").unwrap();
        let editor = fake_editor(dir.path(), "exit 3");
        assert!(!run_editor(&editor, &init).unwrap());
        // What the editor wrote stayed in the file: the outcome is only the
        // exit, and this one wrote nothing.
        assert_eq!(std::fs::read_to_string(&init).unwrap(), "-- before\n");
    }
}
