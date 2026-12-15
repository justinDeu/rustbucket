//! Who may move the daemon, or give a session self-dev rights: the owner,
//! from outside the daemon. Every process the daemon starts through its
//! `Exec` (tool commands, jobs, hooks, monitors, MCP servers) carries a
//! marker that names the daemon's data dir, and the commands that restart,
//! update or swap the daemon, or grant self-dev rights, refuse to act on that
//! data dir under it. A self-dev session's agent has one way to move its
//! daemon: the `selfdev_reload` tool.
//!
//! This is not a sandbox. A same-user process can unset the marker. The
//! checks keep an agent from slipping into a restart or a swap by habit,
//! from a command it found in `--help`.
use anyhow::Result;
use std::ffi::{OsStr, OsString};
use std::path::Path;

/// Set on every process the daemon starts through its `Exec`. The value is
/// the daemon's data dir.
pub use rb_daemon::control::TOOL_MARKER;

/// Puts [`TOOL_MARKER`] on every process the daemon starts.
pub struct ToolMarker {
    data_dir: OsString,
}

impl ToolMarker {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.as_os_str().to_owned(),
        }
    }
}

impl rb_tools::exec::ExecWrapper for ToolMarker {
    fn wrap(
        &self,
        mut spec: rb_tools::exec::ProcessSpec,
    ) -> Result<rb_tools::exec::ProcessSpec, rb_tools::exec::ExecError> {
        spec.env.set(TOOL_MARKER, self.data_dir.clone());
        Ok(spec)
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Whether `marker` (the value of [`TOOL_MARKER`]) says this process runs
/// inside a tool of the daemon on `data_dir`. A marker of another data dir
/// is an agent testing an isolated daemon of its own, which is allowed.
fn marked(marker: Option<&OsStr>, data_dir: &Path) -> bool {
    marker.is_some_and(|marker| !marker.is_empty() && same_dir(Path::new(marker), data_dir))
}

/// What an agent should do instead of a command it may not run.
const USE_THE_TOOL: &str = "A self-dev session's agent moves the daemon onto a binary it built \
     with its selfdev_reload tool. Without that tool the session has no self-dev rights, and \
     only the owner gives them, from a terminal (`rustbucket --self-dev`) or the TUI \
     (`/selfdev on`).";

/// What an agent should do instead of starting the dangerous mode.
const USE_THE_OWNER: &str = "Only the owner starts a session in it, with `rustbucket --dangerous` \
     or `rustbucket run --dangerous` from a terminal outside the agent's tools.";

/// Refuse `command` when it runs inside a tool of the daemon on `data_dir`.
pub fn refuse_inside_tool(data_dir: &Path, command: &str) -> Result<()> {
    refuse_marked(std::env::var_os(TOOL_MARKER).as_deref(), data_dir, command)
}

fn refuse_marked(marker: Option<&OsStr>, data_dir: &Path, command: &str) -> Result<()> {
    if !marked(marker, data_dir) {
        return Ok(());
    }
    let why = match command {
        "server restart" | "server restart-worker" => {
            "it runs inside a tool of the daemon it would restart, and stopping that daemon kills \
             the turn that runs it, mid-step"
        }
        "update" | "server handoff recover" => {
            "it runs inside a tool of the daemon it would move: a shell command cannot park your \
             own turn, so the swap would wait on it"
        }
        "--dangerous" => {
            "the dangerous mode is the owner's to start, and this runs inside a tool of that daemon"
        }
        _ => "self-dev rights are the owner's to give, and this runs inside a tool of that daemon",
    };
    let instead = if command == "--dangerous" {
        USE_THE_OWNER
    } else {
        USE_THE_TOOL
    };
    anyhow::bail!("`rustbucket {command}` refused: {why}. {instead}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_of_this_data_dir_refuses_and_names_the_tool() {
        let dir = rb_testing::TestDir::new();
        let marker = dir.path().as_os_str().to_owned();
        for command in ["server restart", "update", "--self-dev"] {
            let message = refuse_marked(Some(&marker), dir.path(), command)
                .unwrap_err()
                .to_string();
            assert!(message.contains(command), "{message}");
            assert!(message.contains("selfdev_reload"), "{message}");
        }
    }

    #[test]
    fn dangerous_is_refused_inside_a_tool_with_its_own_advice() {
        let dir = rb_testing::TestDir::new();
        let marker = dir.path().as_os_str().to_owned();
        let message = refuse_marked(Some(&marker), dir.path(), "--dangerous")
            .unwrap_err()
            .to_string();
        assert!(message.contains("--dangerous"), "{message}");
        assert!(message.contains("owner's to start"), "{message}");
        assert!(!message.contains("selfdev_reload"), "{message}");
        assert!(refuse_marked(None, dir.path(), "--dangerous").is_ok());
    }

    #[test]
    fn a_marker_of_another_data_dir_or_none_allows() {
        let dir = rb_testing::TestDir::new();
        let other = rb_testing::TestDir::new();
        let marker = other.path().as_os_str().to_owned();
        assert!(refuse_marked(Some(&marker), dir.path(), "server restart").is_ok());
        assert!(refuse_marked(None, dir.path(), "server restart").is_ok());
        assert!(refuse_marked(Some(OsStr::new("")), dir.path(), "server restart").is_ok());
    }

    #[test]
    fn the_marker_matches_another_spelling_of_the_same_dir() {
        let dir = rb_testing::TestDir::new();
        let dotted = dir.path().join(".");
        assert!(marked(Some(dotted.as_os_str()), dir.path()));
    }

    #[test]
    fn the_marker_wrapper_names_the_data_dir() {
        use rb_tools::exec::{ExecPurpose, ExecWrapper, ProcessSpec};
        let spec = ProcessSpec::new(
            "sh",
            "/",
            ExecPurpose::Tool {
                name: "shell".into(),
            },
        );
        let spec = ToolMarker::new(Path::new("/data")).wrap(spec).unwrap();
        assert_eq!(
            spec.env.set.get(OsStr::new(TOOL_MARKER)),
            Some(&OsString::from("/data"))
        );
    }
}
