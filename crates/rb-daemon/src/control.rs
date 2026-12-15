//! The daemon's control socket: swaps, and the supervisor that carries one
//! out. Deliberately separate from session IPC. Like the user's state files,
//! it is not a sandbox against hostile same-UID code: a request that changes
//! anything is refused from a process the daemon started (its tool marker),
//! which keeps an agent from moving its daemon by habit.
use crate::handoff::{Checkpoint, Ready, VerifiedCandidate, binary_sha256};
use anyhow::{Context, Result, ensure};
use rb_ipc::swap::{SwapEvent, SwapRequester};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub(crate) mod server;

pub const FORMAT: &str = "rb-session-checkpoint-v1";

/// The environment variable every process the daemon starts carries: the
/// daemon's data dir. A control request from such a process is refused.
pub const TOOL_MARKER: &str = "RUSTBUCKET_TOOL_DAEMON";

/// What a swap moves onto, and what a rollback restores.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum SwapKind {
    /// An owner restart, including onto the same binary. No install to undo.
    Restart,
    /// A binary a self-dev session built.
    Selfdev,
    /// An update `rustbucket update` installed at `install`. A rollback puts
    /// `<install>.prev` back and marks `sequence` bad.
    Update {
        install: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
    },
    /// `rustbucket update --rollback`: the binary restored at `install`.
    Rollback { install: PathBuf },
}

impl SwapKind {
    /// What the swap's events say the binary is.
    pub fn provenance(&self, candidate: &VerifiedCandidate) -> String {
        match self {
            Self::Restart => "restart".into(),
            Self::Selfdev => candidate.provenance.clone(),
            Self::Update {
                sequence: Some(sequence),
                ..
            } => format!("update:{sequence}"),
            Self::Update { .. } => "update".into(),
            Self::Rollback { .. } => "rollback".into(),
        }
    }
}

/// The owner's request: move the daemon onto `binary`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwapRequest {
    pub binary: PathBuf,
    pub kind: SwapKind,
}

/// What the daemon hands the supervisor it starts once a swap drained:
/// `<data dir>/handoff/plan.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwapPlan {
    pub generation: u64,
    pub candidate: VerifiedCandidate,
    pub kind: SwapKind,
    pub from_build: String,
    pub requested_by: Vec<SwapRequester>,
    /// The sessions whose own candidate a newer request replaced.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub superseded: Vec<String>,
    /// The interactive clients attached when the old daemon handed over.
    #[serde(default)]
    pub clients: u32,
}

/// How a swap ended, written by the supervisor before it commits, for the
/// daemon that runs after it and for `rustbucket update`:
/// `<data dir>/handoff/outcome.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwapOutcome {
    pub generation: u64,
    pub committed: bool,
    /// For a rollback: where it failed and why.
    pub phase: rb_ipc::swap::SwapPhase,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub log_tail: Vec<String>,
    /// The sessions the old daemon had live.
    #[serde(default)]
    pub sessions_kept: u32,
    /// The interactive clients attached when the old daemon handed over.
    #[serde(default)]
    pub clients: u32,
}

/// An update `rustbucket update` installed and the daemon did not move onto
/// yet: the owner cancelled the drain, or the daemon was busy. The daemon
/// applies it at its next idle window: `<data dir>/update/pending.json`.
///
/// The file is a request any write to the data dir could forge, so the
/// daemon takes only an update or a rollback of the binary the installer
/// record names, with the sha256 written here when it was staged.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingSwap {
    pub request: SwapRequest,
    /// The sha256 of the binary at `request.binary` when it was installed.
    pub sha256: String,
    /// Unix seconds.
    pub since: u64,
}

pub fn pending_path(data: &Path) -> PathBuf {
    data.join("update/pending.json")
}

/// What the installer wrote: `<data dir>/update/source`. Program state, per
/// machine, never the user's Lua. Where updates come from, and the binary
/// they replace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallerRecord {
    pub source: String,
    pub channel: String,
    /// The binary the installer put in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<PathBuf>,
}

pub fn installer_record_path(data: &Path) -> PathBuf {
    data.join("update/source")
}

/// Whether the installer record in `data` names `binary` as the installed
/// binary: the only binary a pending update may move the daemon onto.
pub fn installer_names(data: &Path, binary: &Path) -> bool {
    let Some(recorded) = InstallerRecord::read(data)
        .ok()
        .flatten()
        .and_then(|record| record.install)
    else {
        return false;
    };
    match (
        std::fs::canonicalize(binary),
        std::fs::canonicalize(&recorded),
    ) {
        (Ok(binary), Ok(recorded)) => binary == recorded,
        _ => false,
    }
}

impl InstallerRecord {
    pub fn read(data: &Path) -> Result<Option<Self>> {
        let path = installer_record_path(data);
        read_json(&path).with_context(|| format!("{} is not an installer record", path.display()))
    }

    pub fn write(&self, data: &Path) -> Result<()> {
        write_json(&installer_record_path(data), self)
    }
}

pub fn plan_path(data: &Path) -> PathBuf {
    data.join("handoff/plan.json")
}

pub fn outcome_path(data: &Path) -> PathBuf {
    data.join("handoff/outcome.json")
}

/// Write `value` to `path` whole and durably: a reader sees the old file or
/// the new one.
pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().context("no parent directory")?;
    std::fs::create_dir_all(dir)?;
    let temporary = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// `path` as `T`, `None` when it does not exist.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Status,
    Inspect,
    /// The owner moves the daemon onto an installed binary. The answer
    /// streams `Event` lines until the swap switches or ends, then a last
    /// `Ok`, `Error` or `Refused`.
    Swap(SwapRequest),
    /// The owner stops a swap that still drains. An update stays installed
    /// and pending.
    Cancel {
        generation: u64,
    },
    /// Hear a swap's events as they come, until it switches or ends.
    Watch,
    Drain {
        generation: u64,
    },
    Checkpoint {
        generation: u64,
    },
    Reopen {
        generation: u64,
    },
    Exit {
        generation: u64,
        #[serde(default)]
        to_build: Option<String>,
    },
    Ready {
        generation: u64,
    },
    /// A dormant generation answers a client's hello as its session socket
    /// would: the ready gate's handshake.
    Handshake {
        generation: u64,
        hello: String,
    },
    Commit {
        generation: u64,
    },
}

impl Request {
    /// Whether the request changes the daemon, and so is refused from a
    /// process the daemon started.
    fn changes_daemon(&self) -> bool {
        !matches!(
            self,
            Self::Status
                | Self::Inspect
                | Self::Watch
                | Self::Ready { .. }
                | Self::Handshake { .. }
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Identity {
    pub pid: u32,
    pub executable: PathBuf,
    pub sha256: String,
    pub protocol: u32,
    pub generation: u64,
    #[serde(default)]
    pub dormant: bool,
    /// The build this daemon reports.
    #[serde(default)]
    pub build: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    /// Older daemons lack restart support and invoke an obsolete handoff command.
    #[serde(default)]
    pub supports_restart: bool,
    #[serde(default)]
    pub interactive_clients: Option<u32>,
    pub pid: u32,
    pub protocol: u32,
    pub generation: u64,
    pub dormant: bool,
    #[serde(default)]
    pub fenced: bool,
    /// A swap of this live daemon is in progress: draining or handed to its
    /// supervisor, and not yet exited or reopened.
    #[serde(default)]
    pub draining: bool,
    /// The supervisor process the daemon watches while it hands over. If it
    /// exits first, the daemon aborts the swap and reopens by itself.
    #[serde(default)]
    pub supervisor: Option<u32>,
}

/// What made a swap refuse, by kind, and what to do about it.
pub use rb_engine::{HandoffBlocker as Blocker, HandoffRefusal as Refusal};

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Ok,
    Status(Status),
    Identity(Identity),
    Checkpoint(Checkpoint),
    Ready(Ready),
    /// The welcome line a handshake got.
    Welcome(String),
    /// One event of a swap, streamed before the last response.
    Event(SwapEvent),
    Error(String),
    /// A refusal a caller tells apart by its kind. [`call`] returns it as
    /// an error whose chain holds the [`Refusal`].
    Refused(Refusal),
}

/// No daemon answers on the control socket: nothing listens there, or the
/// socket is gone. A supervisor tells this apart from a daemon that refused.
#[derive(Debug)]
pub struct NoDaemon(pub std::io::Error);

impl std::fmt::Display for NoDaemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no daemon answers on the control socket: {}", self.0)
    }
}

impl std::error::Error for NoDaemon {}

impl NoDaemon {
    /// Whether `error`'s chain says no daemon was there to answer.
    pub fn in_chain(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| cause.is::<Self>())
    }
}

/// Refuse stale/direct launches before constructing an engine (which loads
/// owner configuration). The server repeats these checks under its runtime lease.
pub fn preflight(data: &Path) -> Result<()> {
    use crate::handoff::{Journal, Phase};
    let bytes = match std::fs::read(data.join("handoff/journal.json")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure!(
                std::env::var_os("RUSTBUCKET_HANDOFF_GENERATION").is_none(),
                "dormant launch without journal"
            );
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    let j: Journal = serde_json::from_slice(&bytes)?;
    ensure!(j.version == 1, "unsupported activation journal");
    let active = if let Ok(generation) = std::env::var("RUSTBUCKET_HANDOFF_GENERATION") {
        ensure!(
            generation.parse::<u64>()? == j.generation,
            "stale dormant generation"
        );
        ensure!(
            matches!(j.phase, Phase::Starting | Phase::Rollback),
            "dormant launch outside activation"
        );
        if j.phase == Phase::Rollback {
            &j.old
        } else {
            &j.candidate
        }
    } else {
        match j.phase {
            Phase::Committed => &j.candidate,
            Phase::Aborted | Phase::RolledBack => &j.old,
            _ => anyhow::bail!(
                "activation incomplete; owner must run rustbucket server handoff recover"
            ),
        }
    };
    ensure!(
        executable_sha256()? == active.sha256,
        "stale daemon executable"
    );
    Ok(())
}

/// Move a terminal journal aside, so the next launch starts the binary a
/// launcher names instead of the retained active one. For a launch that
/// installed a new binary with no daemon running. Nothing happens to a
/// journal of a swap still in progress: that one errors.
pub fn archive_terminal_journal(data: &Path, why: &str) -> Result<()> {
    use crate::handoff::{Journal, Phase};
    let path = data.join("handoff/journal.json");
    let Some(journal) = read_json::<Journal>(&path)? else {
        return Ok(());
    };
    ensure!(
        matches!(
            journal.phase,
            Phase::Committed | Phase::Aborted | Phase::RolledBack
        ),
        "a daemon swap is unfinished (generation {}, phase {:?}); run `rustbucket server handoff recover`",
        journal.generation,
        journal.phase
    );
    let archive = path.with_file_name(format!(
        "journal.before-{why}-{}-{}.json",
        journal.generation,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::rename(&path, archive)?;
    Ok(())
}

// The running executable inode is immutable; replacing its pathname does not
// change /proc/self/exe. Reuse this attestation across preflight and readiness.
fn executable_sha256() -> Result<&'static str> {
    static DIGEST: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if DIGEST.get().is_none() {
        let digest = binary_sha256(Path::new("/proc/self/exe"))?;
        let _ = DIGEST.set(digest);
    }
    Ok(DIGEST
        .get()
        .expect("executable digest initialized")
        .as_str())
}

pub fn socket_path(socket: &Path) -> PathBuf {
    socket.with_extension("control")
}

async fn connect(socket: &Path) -> Result<tokio::net::UnixStream> {
    match tokio::net::UnixStream::connect(socket_path(socket)).await {
        Ok(stream) => Ok(stream),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            Err(NoDaemon(error).into())
        }
        Err(error) => Err(error.into()),
    }
}

fn settle(response: Response) -> Result<Response> {
    match response {
        Response::Error(error) => anyhow::bail!("{error}"),
        Response::Refused(refusal) => Err(refusal.into()),
        response => Ok(response),
    }
}

pub async fn call(socket: &Path, request: Request) -> Result<Response> {
    tokio::time::timeout(Duration::from_secs(70), async {
        let mut stream = connect(socket).await?;
        let mut bytes = serde_json::to_vec(&request)?;
        bytes.push(b'\n');
        stream.write_all(&bytes).await?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).await?;
        settle(serde_json::from_str(&line)?)
    })
    .await
    .context("supervisor control timeout")?
}

/// Send a request whose answer streams swap events: each goes to `event`
/// as it comes, and the last response is returned. No timeout: a drain
/// waits as long as the work it waits for. The connection ending without a
/// last response is an error that names it.
pub async fn call_streaming(
    socket: &Path,
    request: Request,
    mut event: impl FnMut(SwapEvent),
) -> Result<Response> {
    let mut stream = connect(socket).await?;
    let mut bytes = serde_json::to_vec(&request)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    let mut lines = BufReader::new(stream).lines();
    loop {
        let Some(line) = lines.next_line().await? else {
            anyhow::bail!("the daemon closed the control connection");
        };
        match serde_json::from_str(&line)? {
            Response::Event(swap) => event(swap),
            response => return settle(response),
        }
    }
}

/// Hash durable session bytes, names and lengths in a deterministic order.
/// No symlinks, migrations, or loading scripts are involved in attestation.
pub fn checkpoint(sessions: &Path) -> Result<Checkpoint> {
    use sha2::{Digest, Sha256};
    fn visit(root: &Path, path: &Path, hash: &mut Sha256) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let mut entries = std::fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let kind = entry.file_type()?;
            ensure!(!kind.is_symlink(), "checkpoint contains symlink");
            let name = path.strip_prefix(root)?.as_os_str().as_encoded_bytes();
            hash.update((name.len() as u64).to_le_bytes());
            hash.update(name);
            if kind.is_dir() {
                hash.update(b"directory");
                visit(root, &path, hash)?;
            } else {
                ensure!(kind.is_file(), "checkpoint contains nonregular file");
                hash.update(std::fs::metadata(&path)?.len().to_le_bytes());
                hash.update(binary_sha256(&path)?.as_bytes());
            }
        }
        Ok(())
    }
    let mut hash = Sha256::new();
    visit(sessions, sessions, &mut hash)?;
    Ok(Checkpoint {
        digest: format!("{:x}", hash.finalize()),
        format: FORMAT.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_requests_that_change_nothing_pass_from_a_daemon_process() {
        for request in [
            Request::Status,
            Request::Inspect,
            Request::Watch,
            Request::Ready { generation: 1 },
            Request::Handshake {
                generation: 1,
                hello: String::new(),
            },
        ] {
            assert!(!request.changes_daemon());
        }
        for request in [
            Request::Swap(SwapRequest {
                binary: "/x".into(),
                kind: SwapKind::Selfdev,
            }),
            Request::Cancel { generation: 1 },
            Request::Drain { generation: 1 },
            Request::Checkpoint { generation: 1 },
            Request::Reopen { generation: 1 },
            Request::Exit {
                generation: 1,
                to_build: None,
            },
            Request::Commit { generation: 1 },
        ] {
            assert!(request.changes_daemon());
        }
    }

    #[test]
    fn self_attestation_is_correct_and_reuses_the_cached_digest() {
        let first = executable_sha256().unwrap();
        let second = executable_sha256().unwrap();
        assert!(std::ptr::eq(first.as_ptr(), second.as_ptr()));
        assert_eq!(first, binary_sha256(Path::new("/proc/self/exe")).unwrap());
    }

    #[test]
    fn a_terminal_journal_is_archived_and_an_unfinished_one_refuses() {
        use crate::handoff::{Journal, Phase};
        let dir = rb_testing::TestDir::new();
        let artifact = VerifiedCandidate {
            path: "/x".into(),
            sha256: "0".repeat(64),
            protocol: 1,
            provenance: "test".into(),
            reversible_checkpoint_format: FORMAT.into(),
            build: String::new(),
        };
        let mut journal = Journal {
            version: 1,
            generation: 4,
            phase: Phase::Draining,
            old: artifact.clone(),
            candidate: artifact,
            checkpoint: None,
            failure: None,
            diagnostics: Vec::new(),
        };
        write_json(&dir.join("handoff/journal.json"), &journal).unwrap();
        assert!(archive_terminal_journal(&dir, "update").is_err());
        journal.phase = Phase::Committed;
        write_json(&dir.join("handoff/journal.json"), &journal).unwrap();
        archive_terminal_journal(&dir, "update").unwrap();
        assert!(!dir.join("handoff/journal.json").exists());
        archive_terminal_journal(&dir, "update").unwrap();
    }
}
