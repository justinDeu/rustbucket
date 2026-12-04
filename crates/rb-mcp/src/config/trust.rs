//! Which servers the user turned off, per project. Kept in one JSON file
//! under the data dir.
//!
//! Which project servers may start is not kept here: the engine's
//! `TrustStore` holds workspace trust and per-server approvals, because they
//! are one decision about running a project's code.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Projects {
    #[serde(default)]
    projects: BTreeMap<String, Decisions>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Decisions {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    disabled: BTreeSet<String>,
}

impl Decisions {
    fn is_empty(&self) -> bool {
        self.disabled.is_empty()
    }
}

/// The decisions file. Every change is written at once.
#[derive(Debug)]
pub struct ServerDecisions {
    path: PathBuf,
    state: Mutex<Projects>,
}

impl ServerDecisions {
    /// The decisions in `path`. A missing or unreadable file holds none.
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let state = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            path,
            state: Mutex::new(state),
        }
    }

    /// Whether the user turned `server` off in `project`.
    pub fn is_disabled(&self, project: &Path, server: &str) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .projects
            .get(&key(project))
            .is_some_and(|d| d.disabled.contains(server))
    }

    pub fn set_disabled(
        &self,
        project: &Path,
        server: &str,
        disabled: bool,
    ) -> std::io::Result<()> {
        self.change(project, |d| {
            if disabled {
                d.disabled.insert(server.to_string());
            } else {
                d.disabled.remove(server);
            }
        })
    }

    fn change(&self, project: &Path, edit: impl FnOnce(&mut Decisions)) -> std::io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let project = key(project);
        let decisions = state.projects.entry(project.clone()).or_default();
        edit(decisions);
        if decisions.is_empty() {
            state.projects.remove(&project);
        }
        let text = serde_json::to_string_pretty(&*state).map_err(std::io::Error::other)?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.path)
    }
}

fn key(project: &Path) -> String {
    project.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabling_persists_and_enabling_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("servers.json");
        let project = Path::new("/work/p");
        let decisions = ServerDecisions::load(&path);
        decisions.set_disabled(project, "fs", true).unwrap();
        assert!(ServerDecisions::load(&path).is_disabled(project, "fs"));
        decisions.set_disabled(project, "fs", false).unwrap();
        assert!(!ServerDecisions::load(&path).is_disabled(project, "fs"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().trim(),
            r#"{
  "projects": {}
}"#
        );
    }
}
