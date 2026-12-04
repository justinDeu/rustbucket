//! Durable single-worker development queue, independent of session jobs.
//! Stages run in a private declared-input snapshot, never the live worktree.
//! External process inputs are not confined: activation remains prohibited.
pub mod reload;

/// The guard that resolves a late `selfdev_reload` receipt before a provider
/// request.
pub(crate) fn request_guard(
    lifecycle: &std::sync::Arc<rb_script::admission::Lifecycle>,
) -> Option<std::sync::Arc<dyn rb_agent::turn::RequestGuard>> {
    Some(std::sync::Arc::new(reload::ReloadRequestGuard(
        lifecycle.clone(),
    )))
}

use anyhow::{Result, anyhow, bail, ensure};
use rb_ipc::development::*;
use rb_tools::exec::{Exec, ExecPurpose, ProcessSpec};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::PermissionsExt,
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
const MAX_RECORDS: usize = 128;
const MAX_PENDING: usize = 32;
const LOG_BYTES: usize = 8192;
const FILE_BYTES: u64 = 64 * 1024 * 1024;
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Journal {
    records: Vec<DevelopmentStatus>,
    /// Copies from older journals that crashed before recording their artifacts.
    #[serde(default)]
    orphan_bytes: u64,
}
struct State {
    journal: Journal,
    worker: bool,
    cancel: BTreeMap<String, CancellationToken>,
    authority: BTreeMap<String, Exec>,
    stopped: bool,
}
pub struct Development {
    root: PathBuf,
    state: Mutex<State>,
    idle: Notify,
}
fn terminal(state: &DevelopmentState) -> bool {
    !matches!(state, DevelopmentState::Queued | DevelopmentState::Running)
}
fn relative(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && path.len() <= 256
            && Path::new(path)
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
        "expected relative file path"
    );
    Ok(())
}
fn file(root: &Path, name: &str) -> Result<PathBuf> {
    relative(name)?;
    let path = root.join(name).canonicalize()?;
    ensure!(
        path.starts_with(root) && path.is_file(),
        "file outside worktree"
    );
    Ok(path)
}
fn bytes(path: &Path) -> Result<Vec<u8>> {
    read_bytes(fs::File::open(path)?)
}
fn read_bytes(file: fs::File) -> Result<Vec<u8>> {
    ensure!(file.metadata()?.is_file(), "expected regular file");
    let mut out = Vec::new();
    file.take(FILE_BYTES + 1).read_to_end(&mut out)?;
    ensure!(
        out.len() as u64 <= FILE_BYTES,
        "file exceeds development size limit"
    );
    Ok(out)
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn input_file(root: &Path, name: &str) -> Result<fs::File> {
    relative(name)?;
    let mut file = fs::File::open(root)?;
    let mut parts = Path::new(name).components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(part) = part else {
            unreachable!()
        };
        let part_text = part.to_string_lossy();
        ensure!(
            !matches!(
                part_text.as_ref(),
                ".git"
                    | "target"
                    | "_target"
                    | "node_modules"
                    | ".cache"
                    | "auth.json"
                    | "credentials.json"
                    | "secrets.json"
            ) && !part_text.starts_with("credentials.json.")
                && !part_text.starts_with("secrets.json.")
                && !part_text.starts_with("auth.json.")
                && !part_text.starts_with("mcp-auth.json")
                && !part_text.starts_with(".env")
                && !part_text.ends_with(".pem")
                && !part_text.ends_with(".key"),
            "secret/cache input prohibited: {name}"
        );
        use std::os::unix::ffi::OsStrExt;
        let component = std::ffi::CString::new(part.as_bytes())?;
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if parts.peek().is_some() {
                libc::O_DIRECTORY
            } else {
                0
            };
        // Descriptor-relative traversal never follows a replaced symlink ancestor.
        let fd = unsafe { libc::openat(file.as_raw_fd(), component.as_ptr(), flags) };
        ensure!(
            fd >= 0,
            "cannot open source input {name}: {}",
            std::io::Error::last_os_error()
        );
        file = unsafe { fs::File::from_raw_fd(fd) };
    }
    ensure!(
        file.metadata()?.is_file(),
        "input is not a regular file: {name}"
    );
    Ok(file)
}
fn source_bytes(input: fs::File, total: &mut u64) -> Result<Vec<u8>> {
    let length = input.metadata()?.len();
    *total = total
        .checked_add(length)
        .ok_or_else(|| anyhow!("source size overflow"))?;
    ensure!(*total <= 32 * 1024 * 1024, "snapshot exceeds 32 MiB");
    let data = read_bytes(input)?;
    ensure!(
        data.len() as u64 == length,
        "source length changed while reading"
    );
    Ok(data)
}
fn check_inputs(root: &Path, request: &DevelopmentSubmit) -> Result<()> {
    let mut total = 0;
    for (name, expected) in &request.source.inputs {
        ensure!(
            digest(&source_bytes(input_file(root, name)?, &mut total)?) == *expected,
            "source input changed: {name}"
        );
    }
    Ok(())
}
fn snapshot(root: &Path, target: &Path, request: &DevelopmentSubmit) -> Result<()> {
    fs::create_dir(target)?;
    let mut total = 0u64;
    for (name, expected) in &request.source.inputs {
        let input = input_file(root, name)?;
        let mode = 0o400 | (input.metadata()?.permissions().mode() & 0o100);
        let data = source_bytes(input, &mut total)?;
        ensure!(digest(&data) == *expected, "source input changed: {name}");
        let output = target.join(name);
        fs::create_dir_all(output.parent().expect("relative input"))?;
        let mut copy = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output)?;
        copy.write_all(&data)?;
        copy.set_permissions(fs::Permissions::from_mode(mode))?;
        copy.sync_all()?;
    }
    check_inputs(target, request)?;
    fs::File::open(target)?.sync_all()?;
    Ok(())
}
fn source(request: &DevelopmentSubmit) -> Result<PathBuf> {
    let root = PathBuf::from(&request.source.worktree).canonicalize()?;
    ensure!(root.is_dir(), "not a worktree directory");
    check_inputs(&root, request)?;
    Ok(root)
}
fn validate(r: &DevelopmentSubmit) -> Result<()> {
    ensure!(
        !r.operation_id.is_empty() && r.operation_id.len() <= 128,
        "invalid operation id"
    );
    ensure!(
        !r.workflow.is_empty() && !r.source.branch.is_empty() && !r.source.revision.is_empty(),
        "workflow and source identity required"
    );
    ensure!(
        !r.source.inputs.is_empty() && r.source.inputs.len() <= 2048,
        "declare 1..2048 source inputs"
    );
    ensure!((1..=16).contains(&r.stages.len()), "declare 1..16 stages");
    ensure!(serde_json::to_vec(r)?.len() <= 262144, "request too large");
    for (name, hash) in &r.source.inputs {
        relative(name)?;
        ensure!(
            hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid source hash"
        );
    }
    ensure!(
        r.stages.iter().map(|s| s.artifacts.len()).sum::<usize>() <= 8,
        "too many candidate artifacts"
    );
    ensure!(
        r.stages
            .iter()
            .try_fold(0u64, |total, s| total.checked_add(s.timeout_secs))
            .is_some_and(|total| total <= 7200),
        "workflow exceeds two hour limit"
    );
    for stage in &r.stages {
        ensure!(
            !stage.name.is_empty()
                && Path::new(&stage.program).is_absolute()
                && (1..=3600).contains(&stage.timeout_secs),
            "invalid stage or timeout"
        );
        ensure!(stage.artifacts.len() <= 8, "too many artifacts");
        for name in &stage.artifacts {
            relative(name)?;
        }
    }
    Ok(())
}
impl Development {
    pub fn open(root: PathBuf) -> Result<Arc<Self>> {
        Self::open_bootstrap(root, false)
    }

    pub(crate) fn open_bootstrap(root: PathBuf, dormant: bool) -> Result<Arc<Self>> {
        if !dormant {
            fs::create_dir_all(&root)?;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        }
        let path = root.join("journal.json");
        let mut journal: Journal = if path.exists() {
            serde_json::from_slice(&bytes(&path)?)?
        } else {
            Journal::default()
        };
        ensure!(
            journal.records.len() <= MAX_RECORDS,
            "development journal too large"
        );
        for row in &mut journal.records {
            if !terminal(&row.state) {
                row.state = DevelopmentState::Interrupted;
                row.detail = "daemon interrupted; stage outcome unknown, not replayed".into();
            }
        }
        // Account for legacy copies left by a crash before the artifact checkpoint.
        // New journals reserve storage before creating even a partial copy.
        journal.orphan_bytes = 0;
        for (i, row) in journal.records.iter().enumerate() {
            let dir = root.join(format!("candidate-{i}"));
            if !dir.exists() {
                continue;
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                if entry.file_name() == "source" || entry.file_name() == "manifest.json" {
                    continue;
                }
                let path = entry.path();
                if !row.artifacts.iter().any(|a| Path::new(&a.path) == path) {
                    journal.orphan_bytes = journal
                        .orphan_bytes
                        .checked_add(fs::symlink_metadata(path)?.len())
                        .ok_or_else(|| anyhow!("candidate storage size overflow"))?;
                }
            }
        }
        let this = Arc::new(Self {
            root,
            state: Mutex::new(State {
                journal,
                worker: false,
                cancel: BTreeMap::new(),
                authority: BTreeMap::new(),
                stopped: false,
            }),
            idle: Notify::new(),
        });
        if !dormant {
            this.save(&this.state.try_lock().expect("new queue").journal)?;
        }
        Ok(this)
    }

    pub(crate) async fn finish_bootstrap(&self) -> Result<()> {
        fs::create_dir_all(&self.root)?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))?;
        self.save(&self.state.lock().await.journal)
    }
    fn save(&self, journal: &Journal) -> Result<()> {
        let tmp = self.root.join("journal.tmp");
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(&serde_json::to_vec(journal)?)?;
        f.sync_all()?;
        fs::rename(tmp, self.root.join("journal.json"))?;
        fs::File::open(&self.root)?.sync_all()?;
        Ok(())
    }
    pub async fn submit(
        self: &Arc<Self>,
        session: &str,
        request: DevelopmentSubmit,
        exec: Exec,
    ) -> Result<DevelopmentStatus> {
        validate(&request)?;
        let mut s = self.state.lock().await;
        if let Some(row) = s
            .journal
            .records
            .iter()
            .find(|r| r.request.operation_id == request.operation_id)
        {
            ensure!(
                row.session_id == session && row.request == request,
                "operation id conflicts with persisted request"
            );
            return Ok(row.clone());
        }
        ensure!(!s.stopped, "development queue shutting down");
        ensure!(
            s.journal.records.len() < MAX_RECORDS,
            "development journal full"
        );
        ensure!(
            s.journal
                .records
                .iter()
                .filter(|r| !terminal(&r.state))
                .count()
                < MAX_PENDING,
            "development queue full"
        );
        source(&request)?;
        let row = DevelopmentStatus {
            provenance_sha256: digest(&serde_json::to_vec(&request)?),
            toolchain: BTreeMap::new(),
            session_id: session.into(),
            request,
            state: DevelopmentState::Queued,
            stage: None,
            completed_stages: 0,
            artifacts: Vec::new(),
            log: String::new(),
            detail: "declared-input snapshot; external inputs and compatibility unverified; activation prohibited".into(),
        };
        s.journal.records.push(row.clone());
        if let Err(e) = self.save(&s.journal) {
            s.journal.records.pop();
            return Err(e);
        }
        // Retain the submitting session's wrappers across client disconnects.
        // Restarted requests are interrupted, never replayed with new authority.
        s.authority.insert(row.request.operation_id.clone(), exec);
        if !s.worker {
            s.worker = true;
            let queue = self.clone();
            tokio::spawn(async move {
                queue.drive().await;
            });
        }
        Ok(row)
    }
    pub async fn status(&self, session: &str, id: &str) -> Result<DevelopmentStatus> {
        self.state
            .lock()
            .await
            .journal
            .records
            .iter()
            .find(|r| r.session_id == session && r.request.operation_id == id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown development operation"))
    }
    pub async fn cancel(&self, session: &str, id: &str) -> Result<DevelopmentStatus> {
        let mut s = self.state.lock().await;
        let i = s
            .journal
            .records
            .iter()
            .position(|r| r.session_id == session && r.request.operation_id == id)
            .ok_or_else(|| anyhow!("unknown development operation"))?;
        if !terminal(&s.journal.records[i].state) {
            let previous = s.journal.records[i].clone();
            s.journal.records[i].state = DevelopmentState::Cancelled;
            s.journal.records[i].detail = "cancel requested; stage outcome may be unknown".into();
            if let Err(e) = self.save(&s.journal) {
                s.journal.records[i] = previous;
                return Err(e);
            }
            if let Some(token) = s.cancel.get(id) {
                token.cancel();
            }
        }
        Ok(s.journal.records[i].clone())
    }
    /// Wait without cancelling or changing queued/running durable work.
    /// A worker is running or a record has not settled: what makes
    /// [`Self::drain_handoff`] wait or refuse.
    pub(crate) async fn has_unsettled_work(&self) -> bool {
        let s = self.state.lock().await;
        s.worker || !s.journal.records.iter().all(|r| terminal(&r.state))
    }

    pub(crate) async fn drain_handoff(&self) -> Result<()> {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let s = self.state.lock().await;
            if !s.worker {
                ensure!(
                    s.journal.records.iter().all(|r| terminal(&r.state)),
                    "development work is unsettled"
                );
                self.save(&s.journal)?;
                return Ok(());
            }
            drop(s);
            notified.await;
        }
    }

    pub async fn shutdown(&self) {
        loop {
            let notified = self.idle.notified();
            let mut s = self.state.lock().await;
            s.stopped = true;
            for token in s.cancel.values() {
                token.cancel();
            }
            if !s.worker {
                return;
            }
            drop(s);
            notified.await;
        }
    }
    async fn drive(self: Arc<Self>) {
        loop {
            let (i, mut row, token, exec) = {
                let mut s = self.state.lock().await;
                let next = (!s.stopped)
                    .then(|| {
                        s.journal
                            .records
                            .iter()
                            .position(|r| r.state == DevelopmentState::Queued)
                    })
                    .flatten();
                let Some(i) = next else {
                    s.worker = false;
                    self.idle.notify_waiters();
                    return;
                };
                s.journal.records[i].state = DevelopmentState::Running;
                if let Err(e) = self.save(&s.journal) {
                    tracing::error!("development journal: {e}");
                    s.stopped = true;
                    continue;
                }
                let row = s.journal.records[i].clone();
                let token = CancellationToken::new();
                s.cancel
                    .insert(row.request.operation_id.clone(), token.clone());
                let exec = s.authority.remove(&row.request.operation_id);
                (i, row, token, exec)
            };
            let end = match exec {
                Some(exec) => self.execute(i, &mut row, &token, &exec).await,
                None => Err(anyhow!(
                    "submitting session execution authority unavailable"
                )),
            };
            let mut s = self.state.lock().await;
            s.cancel.remove(&row.request.operation_id);
            if s.journal.records[i].state == DevelopmentState::Cancelled {
                row.state = DevelopmentState::Cancelled;
                row.detail = "cancelled; process group reaped".into();
            } else {
                row.state = if s.stopped {
                    DevelopmentState::Interrupted
                } else if end.is_ok() {
                    DevelopmentState::Succeeded
                } else {
                    DevelopmentState::Failed
                };
                if let Err(e) = end {
                    row.detail = format!("{e:#}");
                }
            }
            if row.state == DevelopmentState::Succeeded {
                let manifest = self.root.join(format!("candidate-{i}/manifest.json"));
                let written = (|| -> Result<()> {
                    let mut file = fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&manifest)?;
                    file.write_all(&serde_json::to_vec(&row)?)?;
                    file.sync_all()?;
                    file.set_permissions(fs::Permissions::from_mode(0o400))?;
                    fs::File::open(manifest.parent().expect("candidate directory"))?.sync_all()?;
                    Ok(())
                })();
                if let Err(e) = written {
                    row.state = DevelopmentState::Failed;
                    row.detail = format!("candidate manifest: {e:#}");
                }
            }
            s.journal.records[i] = row;
            if let Err(e) = self.save(&s.journal) {
                tracing::error!("development journal: {e}");
                s.stopped = true;
            }
        }
    }
    async fn execute(
        &self,
        i: usize,
        row: &mut DevelopmentStatus,
        token: &CancellationToken,
        exec: &Exec,
    ) -> Result<()> {
        let live = source(&row.request)?;
        let dir = self.root.join(format!("candidate-{i}"));
        fs::create_dir(&dir)?;
        let root = dir.join("source");
        snapshot(&live, &root, &row.request)?;
        for (n, stage) in row.request.stages.clone().into_iter().enumerate() {
            ensure!(!token.is_cancelled(), "cancelled");
            check_inputs(&root, &row.request)?;
            row.toolchain.insert(
                stage.program.clone(),
                digest(&bytes(Path::new(&stage.program))?),
            );
            row.stage = Some(n);
            {
                let mut s = self.state.lock().await;
                ensure!(
                    s.journal.records[i].state == DevelopmentState::Running,
                    "cancelled"
                );
                s.journal.records[i] = row.clone();
                self.save(&s.journal)?;
            }
            let mut spec = ProcessSpec::new(
                &stage.program,
                &root,
                ExecPurpose::Tool {
                    name: "development_submit".into(),
                },
            )
            .args(&stage.args)
            .timeout(Duration::from_secs(stage.timeout_secs))
            .max_output_bytes(LOG_BYTES / 2);
            spec.env.remove = std::env::vars_os().map(|(key, _)| key).collect();
            for (key, value) in &stage.env {
                spec.env.set(key, value);
            }
            let capture = match exec.capture(spec, Some(token)).await? {
                rb_tools::exec::ExecOutcome::Completed(capture) => capture,
                rb_tools::exec::ExecOutcome::TimedOut(_) => bail!("stage timed out"),
                rb_tools::exec::ExecOutcome::Cancelled(_) => bail!("stage cancelled"),
            };
            let text = format!(
                "\n--- {} ---\n{}\n{}",
                stage.name,
                capture.stdout.text(),
                capture.stderr.text()
            );
            let mut end = LOG_BYTES.saturating_sub(row.log.len()).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            row.log.push_str(&text[..end]);
            ensure!(!token.is_cancelled(), "cancelled");
            ensure!(
                capture.exit.success(),
                "stage {} failed: {:?}",
                stage.name,
                capture.exit
            );
            check_inputs(&root, &row.request)?;
            for (a, name) in stage.artifacts.iter().enumerate() {
                let data = bytes(&file(&root, name)?)?;
                let hash = digest(&data);
                let mut state = self.state.lock().await;
                let used: u64 = state
                    .journal
                    .records
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| *index != i)
                    .flat_map(|(_, r)| &r.artifacts)
                    .chain(&row.artifacts)
                    .map(|a| a.bytes)
                    .sum();
                ensure!(
                    used + state.journal.orphan_bytes + data.len() as u64 <= 512 * 1024 * 1024,
                    "candidate storage full"
                );
                let target = dir.join(format!("{n}-{a}-{hash}"));
                // Reserve durably BEFORE copying. A crash retains this charge
                // even when the copy is incomplete or has not yet been created.
                ensure!(
                    state.journal.records[i].state == DevelopmentState::Running,
                    "cancelled"
                );
                row.artifacts.push(DevelopmentArtifact {
                    stage: n,
                    name: name.clone(),
                    sha256: hash.clone(),
                    bytes: data.len() as u64,
                    path: target.to_string_lossy().into(),
                    activation_eligible: false,
                });
                state.journal.records[i] = row.clone();
                self.save(&state.journal)?;
                drop(state);
                let mut copy = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)?;
                copy.write_all(&data)?;
                copy.sync_all()?;
                copy.set_permissions(fs::Permissions::from_mode(0o500))?;
                ensure!(digest(&bytes(&target)?) == hash, "candidate copy changed");
                fs::File::open(&dir)?.sync_all()?;
            }
            row.completed_stages = n + 1;
        }
        check_inputs(&root, &row.request)?;
        Ok(())
    }
    pub async fn verify_artifacts(&self, session: &str, id: &str) -> Result<()> {
        let row = self.status(session, id).await?;
        ensure!(
            row.state == DevelopmentState::Succeeded,
            "operation did not succeed"
        );
        for a in row.artifacts {
            ensure!(
                digest(&bytes(Path::new(&a.path))?) == a.sha256,
                "candidate artifact mutated"
            );
        }
        bail!(
            "candidates with unconfined external inputs and unverified compatibility are not eligible for activation"
        )
    }
}
pub(crate) mod integration;
pub use integration::{DevelopmentAction, DevelopmentOp};
#[cfg(test)]
mod tests;
