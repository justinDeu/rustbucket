//! Durable activation coordinator for an *external* supervisor.
//!
//! The daemon starts the supervisor once a swap's drain is over; the
//! supervisor checkpoints the old daemon, starts the new one dormant, attests
//! it and commits, or rolls back to the retained old binary. Authority comes
//! from the owner (`rustbucket update`) or a self-dev session
//! (`selfdev_reload`), never from agent or plugin approval. A supervisor
//! restart calls `recover` before accepting another job. No repository,
//! build command, or installation location is assumed.
use crate::runtime_lease::RuntimeLease;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Supplied by a durable build/verification lane. This is evidence, NOT
/// authority to restart. Verification must use the artifact's actual bytes.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifiedCandidate {
    pub path: PathBuf,
    pub sha256: String,
    pub protocol: u32,
    pub provenance: String,
    /// Format compatibility verified by the build lane: activation never runs
    /// irreversible migrations, including during rollback.
    pub reversible_checkpoint_format: String,
    /// The build identity the binary reports (`rustbucket --version`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build: String,
}

/// Only the composition root may classify the source of authority. Never map
/// session input ownership, Auto, tool approval or a project plugin to Owner.
/// Authority is scoped to exact artifact bytes and the current generation.
#[derive(Clone, Debug)]
pub enum ActivationAuthority {
    OwnerCommand { sha256: String, generation: u64 },
    SelfDevelopment { sha256: String, generation: u64 },
    UntrustedActor,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Checkpoint {
    /// Opaque digest of the durable session/queue/task manifest, not a prompt.
    pub digest: String,
    pub format: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ready {
    pub generation: u64,
    pub binary_sha256: String,
    pub protocol: u32,
    pub checkpoint: Checkpoint,
    /// What the started generation's config got wrong that an ordinary
    /// start loads with anyway. Reported, never a reason to refuse.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Prepared,
    Authorized,
    Draining,
    Checkpointed,
    OldExited,
    Starting,
    Ready,
    Committed,
    Rollback,
    RolledBack,
    Aborted,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Journal {
    pub version: u32,
    pub generation: u64,
    pub phase: Phase,
    /// Both binaries are private retained copies, never mutable build outputs.
    pub old: VerifiedCandidate,
    pub candidate: VerifiedCandidate,
    pub checkpoint: Option<Checkpoint>,
    pub failure: Option<String>,
    /// The config diagnostics the generation that came up reported with its
    /// readiness, for the outcome a supervisor prints.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

/// Host operations must be idempotent and generation-fenced, including across
/// supervisor crashes. `exit_old` cannot target a PID alone (PID reuse).
///
/// `drain` confirms the old daemon drained: nothing runs and admission is
/// closed (turns, queue drains/edits, wakes, commands, spawns, served calls,
/// session mutation). The daemon waits for running work itself, with no
/// timeout, before it starts the supervisor.
/// `checkpoint` returns only after durable fallible flush of every session,
/// queue and plugin entry. Session jobs can be canceled honestly; durable dev
/// jobs are separate and never replayed. No approvals survive activation.
///
/// `start` must be dormant: no turn, queue or tool replay, no migrations, no
/// client admission until `commit`. `ready` must attest running executable
/// bytes, protocol, generation AND loaded checkpoint, not just an open socket.
/// `commit` releases that generation's barrier and delivers typed SYSTEM
/// continuation context, never owner_inputs. `abort_drain` reopens the old
/// instance without losing queued input. Rollback starts from the SAME checkpoint.
/// Stop/start must also recognize processes launched just before a journal
/// write/crash, via generation-owned runtime leases rather than remembered PIDs.
pub trait ActivationHost {
    fn drain(&mut self, generation: u64) -> Result<()>;
    fn checkpoint(&mut self, generation: u64) -> Result<Checkpoint>;
    fn abort_drain(&mut self, generation: u64) -> Result<()>;
    fn exit_old(&mut self, generation: u64) -> Result<()>;
    fn start(
        &mut self,
        generation: u64,
        binary: &VerifiedCandidate,
        checkpoint: &Checkpoint,
    ) -> Result<()>;
    fn ready(&mut self, generation: u64) -> Result<Ready>;
    fn stop_generation(&mut self, generation: u64) -> Result<()>;
    fn commit(&mut self, generation: u64) -> Result<()>;
}

/// Owns the supervisor lease for its entire lifetime. Journals are fsynced
/// before irreversible actions, and an interrupted transaction blocks new work.
pub struct Supervisor {
    root: PathBuf,
    _lease: RuntimeLease,
    reconciled: bool,
}

impl Supervisor {
    /// `root` must be a private, trusted user-state directory, never a project
    /// directory. All launch paths must honor the host's runtime generation lock.
    pub fn open(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        ensure!(
            !fs::symlink_metadata(root)?.file_type().is_symlink(),
            "supervisor root is a symlink"
        );
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        let lease = RuntimeLease::acquire(&root.join("supervisor.lock"))?;
        let reconciled = !root.join("journal.json").exists();
        Ok(Self {
            root: root.to_path_buf(),
            _lease: lease,
            reconciled,
        })
    }

    pub fn journal(&self) -> Result<Option<Journal>> {
        match fs::read(self.root.join("journal.json")) {
            Ok(bytes) => {
                let journal: Journal = serde_json::from_slice(&bytes)?;
                ensure!(journal.version == 1, "unsupported handoff journal version");
                Ok(Some(journal))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn activate(
        &mut self,
        old: VerifiedCandidate,
        candidate: VerifiedCandidate,
        authority: ActivationAuthority,
        host: &mut dyn ActivationHost,
    ) -> Result<Journal> {
        let previous = self.journal()?;
        ensure!(
            self.reconciled,
            "recover supervisor journal before activation"
        );
        if let Some(j) = &previous {
            ensure!(terminal(j.phase), "recover interrupted activation first");
        }
        let generation = previous.map_or(Ok(1), |j| {
            j.generation.checked_add(1).context("generation exhausted")
        })?;
        match authority {
            ActivationAuthority::OwnerCommand {
                sha256,
                generation: allowed,
            }
            | ActivationAuthority::SelfDevelopment {
                sha256,
                generation: allowed,
            } if sha256 == candidate.sha256 && allowed == generation => {}
            _ => bail!("activation requires artifact- and generation-scoped owner authority"),
        }
        ensure!(old.protocol == candidate.protocol, "protocol mismatch");
        ensure!(
            !candidate.provenance.is_empty() && !old.provenance.is_empty(),
            "missing verification provenance"
        );
        ensure!(
            !candidate.reversible_checkpoint_format.is_empty()
                && old.reversible_checkpoint_format == candidate.reversible_checkpoint_format,
            "checkpoint format is not rollback compatible"
        );
        // Reject bad evidence before reserving generation artifact names.
        verify_file(&old)?;
        verify_file(&candidate)?;
        self.prune_retained(&old.path);
        let old = self.retain(&old, generation, "old")?;
        let candidate = self.retain(&candidate, generation, "candidate")?;
        let mut j = Journal {
            version: 1,
            generation,
            phase: Phase::Prepared,
            old,
            candidate,
            checkpoint: None,
            failure: None,
            diagnostics: Vec::new(),
        };
        self.save(&j)?;
        self.phase(&mut j, Phase::Authorized)?;
        self.phase(&mut j, Phase::Draining)?;
        let preparation = (|| {
            host.drain(generation)?;
            let checkpoint = host.checkpoint(generation)?;
            ensure!(
                !checkpoint.digest.is_empty()
                    && checkpoint.format == j.old.reversible_checkpoint_format,
                "invalid checkpoint certificate"
            );
            j.checkpoint = Some(checkpoint);
            self.phase(&mut j, Phase::Checkpointed)
        })();
        if let Err(e) = preparation {
            j.failure = Some(format!("{e:#}"));
            // Durable before the reopen: the old daemon reads it to tell the
            // paused agent why its reload did not happen.
            self.save(&j)?;
            // Leave Draining on disk if reopen fails, so recovery retries it.
            abort_drain(host, generation)?;
            self.phase(&mut j, Phase::Aborted)?;
            self.drop_candidate(&j);
            return Err(e.context("activation aborted before old exit"));
        }
        // Persist the point of no return BEFORE exit: recovery cannot assume
        // the old process lives if exit succeeded but the supervisor crashed.
        self.phase(&mut j, Phase::OldExited)?;
        self.reconciled = false;
        let activation = (|| {
            host.exit_old(generation)?;
            self.phase(&mut j, Phase::Starting)?;
            let checkpoint = j.checkpoint.as_ref().context("missing checkpoint")?;
            verify_file(&j.candidate)?;
            host.start(generation, &j.candidate, checkpoint)?;
            let ready = host.ready(generation)?;
            verify_ready(&ready, generation, &j.candidate, checkpoint)?;
            j.diagnostics = ready.diagnostics;
            self.phase(&mut j, Phase::Ready)
        })();
        if let Err(e) = activation {
            j.failure = Some(format!("{e:#}"));
            self.rollback(&mut j, host)?;
            self.reconciled = true;
            return Err(e.context("candidate failed; old binary restored"));
        }
        // Never roll back on a commit-intent write error: rename may have
        // succeeded even if directory fsync failed. Recovery reads disk.
        self.phase(&mut j, Phase::Committed)?;
        host.commit(generation)
            .context("commit intent durable; recover to finish commit")?;
        self.reconciled = true;
        Ok(j)
    }

    /// Recovery needs no renewed authority: it finishes an already-authorized
    /// commit or restores the old daemon. It NEVER launches a candidate again.
    /// A candidate already running with a valid certificate is committed in place.
    pub fn recover(&mut self, host: &mut dyn ActivationHost) -> Result<Option<Journal>> {
        self.reconciled = false;
        let Some(mut j) = self.journal()? else {
            self.reconciled = true;
            return Ok(None);
        };
        match j.phase {
            Phase::Prepared | Phase::Authorized | Phase::Draining | Phase::Checkpointed => {
                if !abort_drain(host, j.generation)? && j.failure.is_none() {
                    j.failure =
                        Some("the daemon stopped during the drain; nothing was replaced".into());
                }
                self.phase(&mut j, Phase::Aborted)?;
                self.drop_candidate(&j);
            }
            Phase::Starting | Phase::Ready => {
                let checkpoint = j.checkpoint.as_ref().context("missing checkpoint")?;
                let attested = host
                    .ready(j.generation)
                    .and_then(|ready| verify_ready(&ready, j.generation, &j.candidate, checkpoint));
                if attested.is_ok() {
                    self.phase(&mut j, Phase::Committed)?;
                    host.commit(j.generation)?;
                } else {
                    self.rollback(&mut j, host)?;
                }
            }
            Phase::OldExited | Phase::Rollback => self.rollback(&mut j, host)?,
            Phase::Committed | Phase::RolledBack => host.commit(j.generation)?,
            Phase::Aborted => {}
        }
        self.reconciled = true;
        Ok(Some(j))
    }

    fn rollback(&self, j: &mut Journal, host: &mut dyn ActivationHost) -> Result<()> {
        self.phase(j, Phase::Rollback)?;
        host.stop_generation(j.generation)?;
        // Idempotently settle an exit interrupted before starting candidate.
        host.exit_old(j.generation)?;
        let checkpoint = j.checkpoint.clone().context("rollback lacks checkpoint")?;
        verify_file(&j.old)?;
        // The old binary served this config moments ago (the daemon checks
        // it starts before it exits), so a failed start is transient: stop
        // what came up and try once more before leaving no daemon.
        let mut attempt = 0;
        let ready = loop {
            let started = host
                .start(j.generation, &j.old, &checkpoint)
                .and_then(|()| host.ready(j.generation))
                .and_then(|ready| {
                    verify_ready(&ready, j.generation, &j.old, &checkpoint).map(|()| ready)
                });
            match started {
                Ok(ready) => break ready,
                Err(error) if attempt == 0 => {
                    attempt += 1;
                    tracing::warn!(error = %format!("{error:#}"), "rollback start failed; retrying once");
                    host.stop_generation(j.generation)?;
                }
                Err(error) => return Err(error.context("rollback start failed twice")),
            }
        };
        j.diagnostics = ready.diagnostics;
        self.phase(j, Phase::RolledBack)?;
        host.commit(j.generation)
    }

    /// A live old daemon found a journal still before its own exit. Its
    /// supervisor is gone (the caller holds the supervisor lease), and the
    /// old daemon never exited, so nothing was replaced: abort it in place.
    /// With `generation`, only that generation is settled. A journal past
    /// the old daemon's exit is left alone and its phase returned.
    pub fn abort_unfinished(
        &mut self,
        generation: Option<u64>,
        failure: &str,
    ) -> Result<Unfinished> {
        let Some(mut j) = self.journal()? else {
            return Ok(Unfinished::Settled);
        };
        if terminal(j.phase) || generation.is_some_and(|g| g != j.generation) {
            return Ok(Unfinished::Settled);
        }
        match j.phase {
            Phase::Prepared
            | Phase::Authorized
            | Phase::Draining
            | Phase::Checkpointed
            | Phase::OldExited => {
                j.failure.get_or_insert_with(|| failure.to_string());
                self.phase(&mut j, Phase::Aborted)?;
                self.drop_candidate(&j);
                self.reconciled = true;
                Ok(Unfinished::Aborted(Box::new(j)))
            }
            phase => Ok(Unfinished::PastExit(phase)),
        }
    }

    /// A dormant generation running `sha256` outlived the supervisor that
    /// started it. Write the outcome `recover` would for a started,
    /// attested generation: the candidate commits, a rollback of the old
    /// binary is rolled back. False when the journal names another
    /// generation or binary, or a phase only `recover` may settle.
    pub fn settle_orphaned_start(&mut self, generation: u64, sha256: &str) -> Result<bool> {
        let Some(mut j) = self.journal()? else {
            return Ok(false);
        };
        if j.generation != generation {
            return Ok(false);
        }
        let outcome = match j.phase {
            Phase::Starting | Phase::Ready if j.candidate.sha256 == sha256 => Phase::Committed,
            Phase::Rollback if j.old.sha256 == sha256 => Phase::RolledBack,
            Phase::Committed if j.candidate.sha256 == sha256 => Phase::Committed,
            Phase::RolledBack if j.old.sha256 == sha256 => Phase::RolledBack,
            _ => return Ok(false),
        };
        if j.phase != outcome {
            self.phase(&mut j, outcome)?;
        }
        self.reconciled = true;
        Ok(true)
    }

    /// Delete retained copies nothing can launch any more: every
    /// `<generation>-<role>-<attempt>` file except the ones the current
    /// journal names and the running executable `running` resolves to.
    /// The daemon may run from a retained copy, and a deleted executable
    /// path breaks every later spawn of `current_exe`.
    fn prune_retained(&self, running: &Path) {
        let mut keep: Vec<PathBuf> = Vec::new();
        if let Ok(Some(j)) = self.journal() {
            keep.push(j.old.path.clone());
            if j.phase != Phase::Aborted {
                keep.push(j.candidate.path.clone());
            }
        }
        if let Ok(target) = fs::read_link(running) {
            let target = target.to_string_lossy();
            keep.push(PathBuf::from(
                target
                    .strip_suffix(" (deleted)")
                    .unwrap_or(&target)
                    .to_string(),
            ));
        }
        keep.push(running.to_path_buf());
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let retained = entry.file_name().to_str().is_some_and(is_retained_name);
            if retained
                && !keep.contains(&path)
                && let Err(error) = fs::remove_file(&path)
            {
                tracing::warn!(path = %path.display(), %error, "retained binary not pruned");
            }
        }
    }

    /// An aborted attempt's candidate is never launched: free its copy now.
    fn drop_candidate(&self, j: &Journal) {
        // Never the old copy: an aborted journal's old binary is the one
        // launchers start.
        if j.phase == Phase::Aborted
            && j.candidate.path.starts_with(&self.root)
            && j.candidate.path != j.old.path
        {
            let _ = fs::remove_file(&j.candidate.path);
        }
    }

    fn retain(
        &self,
        binary: &VerifiedCandidate,
        generation: u64,
        role: &str,
    ) -> Result<VerifiedCandidate> {
        // A crash can leave a copy before the first journal exists. Never
        // reuse or overwrite those unjournaled bytes on the next activation.
        let mut source = File::open(&binary.path)?;
        let mut attempt = 0u64;
        let (path, mut output) = loop {
            let path = self.root.join(format!("{generation}-{role}-{attempt}"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o700)
                .open(&path)
            {
                Ok(output) => break (path, output),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    attempt = attempt
                        .checked_add(1)
                        .context("retention names exhausted")?;
                }
                Err(error) => return Err(error.into()),
            }
        };
        std::io::copy(&mut source, &mut output)?;
        output.sync_all()?;
        let mut retained = binary.clone();
        retained.path = path;
        verify_file(&retained)?;
        fs::set_permissions(&retained.path, fs::Permissions::from_mode(0o500))?;
        File::open(&self.root)?.sync_all()?;
        Ok(retained)
    }

    fn phase(&self, j: &mut Journal, phase: Phase) -> Result<()> {
        let previous = j.phase;
        j.phase = phase;
        if let Err(e) = self.save(j) {
            j.phase = previous;
            return Err(e);
        }
        Ok(())
    }

    fn save(&self, j: &Journal) -> Result<()> {
        let path = self.root.join("journal.next");
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        file.write_all(&serde_json::to_vec(j)?)?;
        file.sync_all()?;
        fs::rename(path, self.root.join("journal.json"))?;
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }
}

/// What [`Supervisor::abort_unfinished`] found.
#[derive(Debug)]
pub enum Unfinished {
    /// No journal, a terminal one, or another generation's.
    Settled,
    /// A journal before the old daemon's exit, now aborted.
    Aborted(Box<Journal>),
    /// A journal past the old daemon's exit: only `recover` settles it.
    PastExit(Phase),
}

/// Reopen the old daemon after a failed preparation. `Ok(false)` when no
/// daemon answered: it died during the drain, so nothing exited by the
/// handoff's doing and the attempt is simply aborted.
fn abort_drain(host: &mut dyn ActivationHost, generation: u64) -> Result<bool> {
    match host.abort_drain(generation) {
        Ok(()) => Ok(true),
        Err(error) if crate::control::NoDaemon::in_chain(&error) => {
            tracing::warn!(%generation, "no daemon to reopen; aborting the handoff");
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// `<generation>-<old|candidate>-<attempt>`, the names [`Supervisor::retain`] makes.
fn is_retained_name(name: &str) -> bool {
    let mut parts = name.splitn(3, '-');
    let digits = |part: Option<&str>| {
        part.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    digits(parts.next())
        && matches!(parts.next(), Some("old" | "candidate"))
        && digits(parts.next())
}

fn terminal(phase: Phase) -> bool {
    matches!(phase, Phase::Committed | Phase::RolledBack | Phase::Aborted)
}

pub fn binary_sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut bytes = [0; 64 * 1024];
    loop {
        let n = file.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        hasher.update(&bytes[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn verify_file(binary: &VerifiedCandidate) -> Result<()> {
    ensure!(
        binary_sha256(&binary.path)? == binary.sha256,
        "binary identity mismatch"
    );
    Ok(())
}

fn verify_ready(
    ready: &Ready,
    generation: u64,
    binary: &VerifiedCandidate,
    checkpoint: &Checkpoint,
) -> Result<()> {
    ensure!(
        ready.generation == generation
            && ready.binary_sha256 == binary.sha256
            && ready.protocol == binary.protocol
            && ready.checkpoint == *checkpoint,
        "readiness identity/protocol/checkpoint/generation mismatch"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
