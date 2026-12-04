use super::*;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

#[derive(Default)]
struct Host {
    calls: Vec<&'static str>,
    fail: Option<&'static str>,
    running: Option<VerifiedCandidate>,
    checkpoint: Option<Checkpoint>,
    wrong_ready: bool,
    /// What readiness reports as config diagnostics.
    diagnostics: Vec<String>,
    /// Starts that fail before one succeeds, whatever stop_generation resets.
    failing_starts: usize,
}
impl Host {
    fn call(&mut self, name: &'static str) -> Result<()> {
        self.calls.push(name);
        ensure!(self.fail != Some(name), "injected {name} failure");
        Ok(())
    }
}
impl ActivationHost for Host {
    fn drain(&mut self, _: u64) -> Result<()> {
        self.call("drain")
    }
    fn checkpoint(&mut self, _: u64) -> Result<Checkpoint> {
        self.call("checkpoint")?;
        Ok(Checkpoint {
            digest: "durable-manifest".into(),
            format: "v1".into(),
        })
    }
    fn abort_drain(&mut self, _: u64) -> Result<()> {
        self.call("abort")
    }
    fn exit_old(&mut self, _: u64) -> Result<()> {
        self.call("exit")
    }
    fn start(&mut self, _: u64, binary: &VerifiedCandidate, checkpoint: &Checkpoint) -> Result<()> {
        self.call("start")?;
        if self.failing_starts > 0 {
            self.failing_starts -= 1;
            anyhow::bail!("injected start failure");
        }
        self.running = Some(binary.clone());
        self.checkpoint = Some(checkpoint.clone());
        Ok(())
    }
    fn ready(&mut self, generation: u64) -> Result<Ready> {
        self.call("ready")?;
        Ok(Ready {
            generation: generation + u64::from(self.wrong_ready),
            binary_sha256: self
                .running
                .as_ref()
                .context("no running generation")?
                .sha256
                .clone(),
            protocol: 2,
            checkpoint: self.checkpoint.clone().unwrap(),
            diagnostics: self.diagnostics.clone(),
        })
    }
    fn stop_generation(&mut self, _: u64) -> Result<()> {
        self.wrong_ready = false;
        self.fail = None;
        self.call("stop")
    }
    fn commit(&mut self, _: u64) -> Result<()> {
        self.call("commit")
    }
}
fn artifact(path: &Path) -> VerifiedCandidate {
    VerifiedCandidate {
        path: path.to_path_buf(),
        sha256: binary_sha256(path).unwrap(),
        protocol: 2,
        provenance: "isolated test verification".into(),
        reversible_checkpoint_format: "v1".into(),
        build: String::new(),
    }
}
fn authorize(binary: &VerifiedCandidate) -> ActivationAuthority {
    ActivationAuthority::OwnerCommand {
        sha256: binary.sha256.clone(),
        generation: 1,
    }
}
fn binaries(dir: &Path) -> (VerifiedCandidate, VerifiedCandidate) {
    let old = dir.join("old-input");
    let new = dir.join("new-input");
    fs::write(&old, b"old executable fixture").unwrap();
    fs::write(&new, b"new executable fixture").unwrap();
    (artifact(&old), artifact(&new))
}

#[test]
fn actor_context_and_unscoped_authority_never_touch_host() {
    let dir = rb_testing::TestDir::new();
    let (old, new) = binaries(&dir);
    let mut supervisor = Supervisor::open(&dir.join("private")).unwrap();
    let mut host = Host::default();
    for authority in [
        ActivationAuthority::UntrustedActor,
        ActivationAuthority::OwnerCommand {
            sha256: new.sha256.clone(),
            generation: 0,
        },
        ActivationAuthority::OwnerCommand {
            sha256: old.sha256.clone(),
            generation: 1,
        },
    ] {
        assert!(
            supervisor
                .activate(old.clone(), new.clone(), authority, &mut host,)
                .is_err()
        );
        assert!(host.calls.is_empty());
        assert!(supervisor.journal().unwrap().is_none());
    }
}

#[test]
fn drain_timeout_and_checkpoint_failure_never_exit_or_start() {
    for failure in ["drain", "checkpoint"] {
        let dir = rb_testing::TestDir::new();
        let (old, new) = binaries(&dir);
        let mut supervisor = Supervisor::open(&dir.join("private")).unwrap();
        let mut host = Host {
            fail: Some(failure),
            ..Host::default()
        };
        assert!(
            supervisor
                .activate(old, new.clone(), authorize(&new), &mut host)
                .is_err()
        );
        assert_eq!(supervisor.journal().unwrap().unwrap().phase, Phase::Aborted);
        assert!(!host.calls.contains(&"exit"));
        assert!(!host.calls.contains(&"start"));
        assert_eq!(host.calls.last(), Some(&"abort"));
    }
}

#[test]
fn readiness_mismatch_rolls_back_same_checkpoint_without_replay() {
    let dir = rb_testing::TestDir::new();
    let (old, new) = binaries(&dir);
    let old_hash = old.sha256.clone();
    let mut supervisor = Supervisor::open(&dir.join("private")).unwrap();
    let mut host = Host {
        wrong_ready: true,
        ..Host::default()
    };
    assert!(
        supervisor
            .activate(old, new.clone(), authorize(&new), &mut host)
            .is_err()
    );
    let j = supervisor.journal().unwrap().unwrap();
    assert_eq!(j.phase, Phase::RolledBack);
    assert_eq!(host.running.unwrap().sha256, old_hash);
    assert_eq!(host.checkpoint, j.checkpoint);
    assert_eq!(
        host.calls,
        [
            "drain",
            "checkpoint",
            "exit",
            "start",
            "ready",
            "stop",
            "exit",
            "start",
            "ready",
            "commit"
        ]
    );
}

#[test]
fn interrupted_supervisor_recovers_every_phase_conservatively() {
    for phase in [
        Phase::Prepared,
        Phase::Authorized,
        Phase::Draining,
        Phase::Checkpointed,
        Phase::OldExited,
        Phase::Starting,
        Phase::Ready,
        Phase::Rollback,
        Phase::Committed,
        Phase::RolledBack,
    ] {
        let dir = rb_testing::TestDir::new();
        let (old, new) = binaries(&dir);
        let root = dir.join("private");
        let mut supervisor = Supervisor::open(&root).unwrap();
        let mut host = Host::default();
        let mut j = supervisor
            .activate(old, new.clone(), authorize(&new), &mut host)
            .unwrap();
        j.phase = phase;
        supervisor.save(&j).unwrap();
        drop(supervisor);
        let mut supervisor = Supervisor::open(&root).unwrap();
        let mut recovered = Host::default();
        let j = supervisor.recover(&mut recovered).unwrap().unwrap();
        match phase {
            Phase::Prepared | Phase::Authorized | Phase::Draining | Phase::Checkpointed => {
                assert_eq!(j.phase, Phase::Aborted);
                assert_eq!(recovered.calls, ["abort"]);
            }
            Phase::Committed | Phase::RolledBack => assert_eq!(recovered.calls, ["commit"]),
            _ => {
                assert_eq!(j.phase, Phase::RolledBack);
                assert_eq!(recovered.running.unwrap().sha256, j.old.sha256);
            }
        }
    }
}

#[test]
fn lost_commit_ack_never_rolls_back_or_reexecutes_on_recovery() {
    let dir = rb_testing::TestDir::new();
    let (old, new) = binaries(&dir);
    let root = dir.join("private");
    let mut supervisor = Supervisor::open(&root).unwrap();
    let mut host = Host {
        fail: Some("commit"),
        ..Host::default()
    };
    assert!(
        supervisor
            .activate(old, new.clone(), authorize(&new), &mut host)
            .is_err()
    );
    assert_eq!(
        supervisor.journal().unwrap().unwrap().phase,
        Phase::Committed
    );
    assert!(!host.calls.contains(&"stop"));
    drop(supervisor);
    let mut supervisor = Supervisor::open(&root).unwrap();
    let mut host = Host::default();
    supervisor.recover(&mut host).unwrap();
    assert_eq!(host.calls, ["commit"]);
}

#[test]
fn interrupted_ready_candidate_is_committed_without_stop_or_relaunch() {
    for phase in [Phase::Starting, Phase::Ready] {
        let dir = rb_testing::TestDir::new();
        let (old, new) = binaries(&dir);
        let root = dir.join("private");
        let mut supervisor = Supervisor::open(&root).unwrap();
        let mut host = Host::default();
        let mut j = supervisor
            .activate(old, new.clone(), authorize(&new), &mut host)
            .unwrap();
        j.phase = phase;
        supervisor.save(&j).unwrap();
        drop(supervisor);
        host.calls.clear();
        let mut supervisor = Supervisor::open(&root).unwrap();
        let j = supervisor.recover(&mut host).unwrap().unwrap();
        assert_eq!(j.phase, Phase::Committed);
        assert_eq!(host.calls, ["ready", "commit"]);
        assert_eq!(host.running.unwrap().sha256, new.sha256);
    }
}

#[test]
fn retention_interrupted_before_first_journal_does_not_poison_retry() {
    for partial_candidate in [false, true] {
        let dir = rb_testing::TestDir::new();
        let (old, new) = binaries(&dir);
        let root = dir.join("private");
        let supervisor = Supervisor::open(&root).unwrap();
        let orphan_old = supervisor.retain(&old, 1, "old").unwrap();
        let orphan_candidate = supervisor.retain(&new, 1, "candidate").unwrap();
        if partial_candidate {
            fs::set_permissions(&orphan_candidate.path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::write(&orphan_candidate.path, b"partial copy").unwrap();
        }
        let orphan_bytes = fs::read(&orphan_candidate.path).unwrap();
        assert!(supervisor.journal().unwrap().is_none());
        drop(supervisor);

        let mut supervisor = Supervisor::open(&root).unwrap();
        let mut host = Host::default();
        assert!(supervisor.recover(&mut host).unwrap().is_none());
        let journal = supervisor
            .activate(old, new.clone(), authorize(&new), &mut host)
            .unwrap();
        assert_eq!(journal.phase, Phase::Committed);
        // Nothing can have launched an unjournaled copy: activation prunes
        // it and retains fresh, verified bytes in its place.
        verify_file(&journal.old).unwrap();
        verify_file(&journal.candidate).unwrap();
        for orphan in [&orphan_old.path, &orphan_candidate.path] {
            assert!(
                [&journal.old.path, &journal.candidate.path].contains(&orphan) || !orphan.exists(),
                "{} survived",
                orphan.display()
            );
        }
        if partial_candidate && journal.candidate.path == orphan_candidate.path {
            assert_ne!(fs::read(&orphan_candidate.path).unwrap(), orphan_bytes);
        }
    }
}

fn retained_names(root: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(root)
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_retained_name(name))
        .collect();
    names.sort();
    names
}

// Regression: every attempt, even one aborted at drain, kept two copies of
// a ~300 MB binary forever.
#[test]
fn activation_keeps_only_the_active_previous_and_running_binaries() {
    let dir = rb_testing::TestDir::new();
    let (old, new) = binaries(&dir);
    let root = dir.join("private");
    let mut supervisor = Supervisor::open(&root).unwrap();
    let mut host = Host::default();
    let authorize_at = |binary: &VerifiedCandidate, generation| ActivationAuthority::OwnerCommand {
        sha256: binary.sha256.clone(),
        generation,
    };
    let first = supervisor
        .activate(old.clone(), new.clone(), authorize_at(&new, 1), &mut host)
        .unwrap();
    // Generation 2 aborts at drain: its candidate copy goes at once.
    let mut failing = Host {
        fail: Some("drain"),
        ..Host::default()
    };
    supervisor
        .activate(
            old.clone(),
            new.clone(),
            authorize_at(&new, 2),
            &mut failing,
        )
        .unwrap_err();
    let aborted = supervisor.journal().unwrap().unwrap();
    assert!(!aborted.candidate.path.exists());
    assert!(
        first.candidate.path.exists(),
        "nothing pruned before the next activation"
    );
    // Generation 3 runs from generation 1's candidate copy.
    let running = artifact(&first.candidate.path);
    let third = supervisor
        .activate(running, new.clone(), authorize_at(&new, 3), &mut host)
        .unwrap();
    assert_eq!(third.phase, Phase::Committed);
    assert_eq!(
        retained_names(&root),
        vec![
            "1-candidate-0".to_string(),
            "2-old-0".to_string(),
            "3-candidate-0".to_string(),
            "3-old-0".to_string(),
        ],
        "the running copy, the last journal's active one, and this journal's pair"
    );
}

// Regression: a daemon that died mid-drain left a Draining journal that
// recovery could not settle without a live daemon to reopen.
#[test]
fn recovery_without_a_daemon_aborts_a_preparation() {
    let dir = rb_testing::TestDir::new();
    let (old, new) = binaries(&dir);
    let root = dir.join("private");
    let mut supervisor = Supervisor::open(&root).unwrap();
    let mut host = NoDaemonHost::default();
    host.0.fail = Some("drain");
    let error = supervisor
        .activate(old, new.clone(), authorize(&new), &mut host)
        .unwrap_err();
    assert!(format!("{error:#}").contains("injected drain failure"));
    let journal = supervisor.journal().unwrap().unwrap();
    assert_eq!(journal.phase, Phase::Aborted);

    // The same, found by recovery after a supervisor crash.
    let mut journal = journal;
    journal.phase = Phase::Draining;
    journal.failure = None;
    supervisor.save(&journal).unwrap();
    let recovered = supervisor.recover(&mut host).unwrap().unwrap();
    assert_eq!(recovered.phase, Phase::Aborted);
    assert!(recovered.failure.unwrap().contains("nothing was replaced"));
}

// The old daemon reads why its reload failed from the journal when it is
// asked to reopen, so the reason must be durable before that request.
#[test]
fn the_failure_is_durable_before_the_reopen() {
    struct Reader {
        inner: Host,
        root: PathBuf,
        seen: Option<String>,
    }
    impl ActivationHost for Reader {
        fn drain(&mut self, g: u64) -> Result<()> {
            self.inner.drain(g)
        }
        fn checkpoint(&mut self, g: u64) -> Result<Checkpoint> {
            self.inner.checkpoint(g)
        }
        fn abort_drain(&mut self, _: u64) -> Result<()> {
            let journal: Journal =
                serde_json::from_slice(&fs::read(self.root.join("journal.json"))?)?;
            self.seen = journal.failure;
            Ok(())
        }
        fn exit_old(&mut self, g: u64) -> Result<()> {
            self.inner.exit_old(g)
        }
        fn start(&mut self, g: u64, b: &VerifiedCandidate, c: &Checkpoint) -> Result<()> {
            self.inner.start(g, b, c)
        }
        fn ready(&mut self, g: u64) -> Result<Ready> {
            self.inner.ready(g)
        }
        fn stop_generation(&mut self, g: u64) -> Result<()> {
            self.inner.stop_generation(g)
        }
        fn commit(&mut self, g: u64) -> Result<()> {
            self.inner.commit(g)
        }
    }
    let dir = rb_testing::TestDir::new();
    let (old, new) = binaries(&dir);
    let root = dir.join("private");
    let mut supervisor = Supervisor::open(&root).unwrap();
    let mut host = Reader {
        inner: Host {
            fail: Some("checkpoint"),
            ..Host::default()
        },
        root,
        seen: None,
    };
    supervisor
        .activate(old, new.clone(), authorize(&new), &mut host)
        .unwrap_err();
    assert!(host.seen.unwrap().contains("injected checkpoint failure"));
}

/// A host whose daemon is gone: reopening it finds no control socket.
#[derive(Default)]
struct NoDaemonHost(Host);
impl ActivationHost for NoDaemonHost {
    fn drain(&mut self, g: u64) -> Result<()> {
        self.0.drain(g)
    }
    fn checkpoint(&mut self, g: u64) -> Result<Checkpoint> {
        self.0.checkpoint(g)
    }
    fn abort_drain(&mut self, _: u64) -> Result<()> {
        Err(
            anyhow::Error::from(crate::control::NoDaemon(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused,
            )))
            .context("reopen"),
        )
    }
    fn exit_old(&mut self, g: u64) -> Result<()> {
        self.0.exit_old(g)
    }
    fn start(&mut self, g: u64, b: &VerifiedCandidate, c: &Checkpoint) -> Result<()> {
        self.0.start(g, b, c)
    }
    fn ready(&mut self, g: u64) -> Result<Ready> {
        self.0.ready(g)
    }
    fn stop_generation(&mut self, g: u64) -> Result<()> {
        self.0.stop_generation(g)
    }
    fn commit(&mut self, g: u64) -> Result<()> {
        self.0.commit(g)
    }
}

#[test]
fn a_live_daemon_aborts_an_unfinished_journal_but_not_one_past_exit() {
    let dir = rb_testing::TestDir::new();
    let (old, new) = binaries(&dir);
    let root = dir.join("private");
    let mut supervisor = Supervisor::open(&root).unwrap();
    let mut journal = Journal {
        version: 1,
        generation: 4,
        phase: Phase::OldExited,
        old,
        candidate: new,
        checkpoint: None,
        failure: None,
        diagnostics: Vec::new(),
    };
    supervisor.save(&journal).unwrap();
    assert!(matches!(
        supervisor.abort_unfinished(Some(3), "x").unwrap(),
        Unfinished::Settled
    ));
    let Unfinished::Aborted(aborted) = supervisor.abort_unfinished(Some(4), "gone").unwrap() else {
        panic!("aborted")
    };
    assert_eq!(aborted.failure.as_deref(), Some("gone"));
    assert_eq!(supervisor.journal().unwrap().unwrap().phase, Phase::Aborted);
    journal.phase = Phase::Starting;
    supervisor.save(&journal).unwrap();
    assert!(matches!(
        supervisor.abort_unfinished(None, "x").unwrap(),
        Unfinished::PastExit(Phase::Starting)
    ));
}

#[test]
fn wrong_hash_rejection_does_not_poison_generation_artifact_names() {
    let dir = rb_testing::TestDir::new();
    let (old, new) = binaries(&dir);
    let mut supervisor = Supervisor::open(&dir.join("private")).unwrap();
    let mut host = Host::default();
    let mut wrong = new.clone();
    wrong.sha256 = old.sha256.clone();
    assert!(
        supervisor
            .activate(old.clone(), wrong.clone(), authorize(&wrong), &mut host,)
            .is_err()
    );
    assert!(host.calls.is_empty());
    assert!(supervisor.journal().unwrap().is_none());
    supervisor
        .activate(old, new.clone(), authorize(&new), &mut host)
        .unwrap();
}

// Process-backed adapter tests actual startup failure/restoration, NOT a daemon
// handoff. The production engine barrier and protocol adapter are not wired.
struct ProcessHost {
    inner: Host,
    child: Option<Child>,
}
impl ProcessHost {
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Drop for ProcessHost {
    fn drop(&mut self) {
        self.stop();
    }
}
impl ActivationHost for ProcessHost {
    fn drain(&mut self, g: u64) -> Result<()> {
        self.inner.drain(g)
    }
    fn checkpoint(&mut self, g: u64) -> Result<Checkpoint> {
        self.inner.checkpoint(g)
    }
    fn abort_drain(&mut self, g: u64) -> Result<()> {
        self.inner.abort_drain(g)
    }
    fn exit_old(&mut self, _: u64) -> Result<()> {
        self.stop();
        Ok(())
    }
    fn start(&mut self, g: u64, binary: &VerifiedCandidate, checkpoint: &Checkpoint) -> Result<()> {
        self.inner.start(g, binary, checkpoint)?;
        self.child = Some(
            Command::new(&binary.path)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );
        Ok(())
    }
    fn ready(&mut self, g: u64) -> Result<Ready> {
        let child = self.child.as_mut().unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "ratchet: a test sleeps instead of waiting on a signal"
        )]
        std::thread::sleep(Duration::from_millis(30));
        ensure!(
            child.try_wait()?.is_none(),
            "candidate exited before readiness"
        );
        let mut ready = self.inner.ready(g)?;
        ready.binary_sha256 = binary_sha256(&PathBuf::from(format!("/proc/{}/exe", child.id())))?;
        Ok(ready)
    }
    fn stop_generation(&mut self, _: u64) -> Result<()> {
        self.stop();
        Ok(())
    }
    fn commit(&mut self, g: u64) -> Result<()> {
        self.inner.commit(g)
    }
}

#[test]
fn isolated_real_process_startup_failure_restores_retained_old_binary() {
    let dir = rb_testing::TestDir::new();
    let old = artifact(Path::new("/bin/cat"));
    let candidate = artifact(Path::new("/bin/false"));
    let mut supervisor = Supervisor::open(&dir.join("private")).unwrap();
    let mut host = ProcessHost {
        inner: Host::default(),
        child: None,
    };
    assert!(
        supervisor
            .activate(
                old.clone(),
                candidate.clone(),
                authorize(&candidate),
                &mut host,
            )
            .is_err()
    );
    let j = supervisor.journal().unwrap().unwrap();
    assert_eq!(j.phase, Phase::RolledBack);
    assert_ne!(j.old.path, old.path);
    assert_eq!(host.ready(j.generation).unwrap().binary_sha256, old.sha256);
    host.stop();
}

/// A candidate of another socket protocol is refused before the host is
/// touched: clients of the running daemon could not read the new one's
/// stream (protocol 3 changed the stream's lines).
#[test]
fn a_candidate_of_another_protocol_never_touches_host() {
    let dir = rb_testing::TestDir::new();
    let (old, mut new) = binaries(&dir);
    new.protocol = old.protocol + 1;
    let mut supervisor = Supervisor::open(&dir.join("private")).unwrap();
    let mut host = Host::default();
    let error = supervisor
        .activate(old, new.clone(), authorize(&new), &mut host)
        .unwrap_err();
    assert!(error.to_string().contains("protocol mismatch"), "{error}");
    assert!(host.calls.is_empty());
    assert!(supervisor.journal().unwrap().is_none());
}

// A config an ordinary start tolerates is reported with readiness and kept
// in the journal for the outcome a supervisor prints; it refuses nothing.
#[test]
fn readiness_diagnostics_reach_the_journal_without_refusing() {
    let dir = rb_testing::TestDir::new();
    let (old, new) = binaries(&dir);
    let mut supervisor = Supervisor::open(&dir.join("private")).unwrap();
    let diagnostic = "init.lua: attempt to call a nil value (global 'oops')".to_string();
    let mut host = Host {
        diagnostics: vec![diagnostic.clone()],
        ..Host::default()
    };
    let journal = supervisor
        .activate(old, new.clone(), authorize(&new), &mut host)
        .unwrap();
    assert_eq!(journal.phase, Phase::Committed);
    assert_eq!(journal.diagnostics, vec![diagnostic.clone()]);
    assert_eq!(
        supervisor.journal().unwrap().unwrap().diagnostics,
        vec![diagnostic]
    );
}

// The old binary served this config moments before: a rollback start that
// fails once is retried, so a transient failure never leaves no daemon.
#[test]
fn a_rollback_start_that_fails_once_is_retried() {
    let dir = rb_testing::TestDir::new();
    let (old, new) = binaries(&dir);
    let mut supervisor = Supervisor::open(&dir.join("private")).unwrap();
    // The candidate fails, then the first rollback start fails too.
    let mut host = Host {
        failing_starts: 2,
        ..Host::default()
    };
    let error = supervisor
        .activate(old.clone(), new.clone(), authorize(&new), &mut host)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("old binary restored"),
        "{error:#}"
    );
    let journal = supervisor.journal().unwrap().unwrap();
    assert_eq!(journal.phase, Phase::RolledBack);
    assert_eq!(host.running.as_ref().unwrap().sha256, old.sha256);
    assert_eq!(host.calls.iter().filter(|c| **c == "start").count(), 3);
}
