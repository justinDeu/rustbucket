//! The session's plan file: the one file plan mode lets the model write.
//!
//! The host puts a [`PlanFile`] in the session's [`ToolState`](crate::ToolState).
//! The turn loop reads it when it builds the session's directory scope, so
//! the file tools may reach the plan's directory without a prompt, and the
//! permission gate tags a call that touches only the plan file `plan.file`,
//! which is what the mode's rule names.

use std::path::{Path, PathBuf};

/// Tag on a permission request whose every path is the session's plan file.
pub const PLAN_FILE_TAG: &str = "plan.file";

/// Where the session's `plan.md` lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFile {
    path: PathBuf,
}

impl PlanFile {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The directory holding the file.
    pub fn dir(&self) -> Option<&Path> {
        self.path.parent()
    }
}
