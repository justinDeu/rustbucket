//! Opt-in development/testing only. No candidate here is eligible for activation.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceEvidence {
    pub worktree: String,
    pub branch: String,
    pub revision: String,
    /// Declared source inputs, relative to worktree, with expected SHA-256.
    /// Only these regular files are copied into a private stage working directory.
    /// Symlinks, common secret names and cache/build directories are refused.
    /// External executable/dependency inputs remain unconfined.
    pub inputs: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevelopmentStage {
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub timeout_secs: u64,
    /// Relative regular files produced by this stage.
    #[serde(default)]
    pub artifacts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevelopmentSubmit {
    pub operation_id: String,
    pub workflow: String,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    pub source: SourceEvidence,
    pub stages: Vec<DevelopmentStage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevelopmentState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevelopmentArtifact {
    pub stage: usize,
    pub name: String,
    pub sha256: String,
    pub bytes: u64,
    /// Private copy, never the mutable build output.
    pub path: String,
    /// Always false until a later isolation/activation contract is implemented.
    pub activation_eligible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevelopmentStatus {
    pub session_id: String,
    pub request: DevelopmentSubmit,
    pub state: DevelopmentState,
    pub stage: Option<usize>,
    pub completed_stages: usize,
    pub artifacts: Vec<DevelopmentArtifact>,
    pub log: String,
    pub detail: String,
    /// SHA-256 of the canonical serialized request (source inputs, workflow and environment).
    #[serde(default)]
    pub provenance_sha256: String,
    /// Observed executable content hashes, keyed by declared absolute program path.
    #[serde(default)]
    pub toolchain: BTreeMap<String, String>,
}
