//! The control endpoint: the swaps of this daemon and the supervisor that
//! carries each out.
//!
//! A swap starts here, from `rustbucket update` (`Request::Swap`), from a
//! self-dev session's `selfdev_reload` ([`rb_engine::SwapHost`]) or from a
//! pending update at an idle window. The daemon drains itself with no
//! timeout, telling every client what it waits for, then writes the plan and
//! starts the supervisor, which checkpoints this daemon, starts the new one
//! dormant, attests it and commits, or rolls back. A request that arrives
//! while a swap drains joins it: one swap serves every requester, with the
//! newest candidate.
//!
//! Each request runs in its own task, so a long drain never stops the daemon
//! from accepting session connections, answering status or hearing a
//! signal. Requests that change the swap are serialized; read-only ones are
//! not.
use super::*;
use crate::handoff::{Journal, Phase, Supervisor, Unfinished};
use anyhow::bail;
use rb_engine::{SharedApp, config::AppConfig};
use rb_ipc::swap::{SwapPhase, WaitItem};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

/// How often a daemon with a pending swap looks for an idle window.
const IDLE_POLL: Duration = Duration::from_secs(15);

/// How long the old daemon gives its clients to read `Restarting` before it
/// exits.
const RESTART_NOTICE: Duration = Duration::from_millis(200);

/// The processes a swap runs, which the composition root knows how to
/// start: the candidate's identity probe and the supervisor.
#[async_trait::async_trait]
pub trait SwapProcesses: Send + Sync {
    /// Run `binary`'s identity probe: what it is, which protocol it speaks
    /// and which checkpoint format it reads.
    async fn describe(&self, binary: &Path) -> Result<VerifiedCandidate>;
    /// Start the supervisor of the swap whose plan is at `plan`, in a
    /// session of its own so it outlives this daemon. Returns its pid.
    fn start_supervisor(&self, plan: &Path) -> Result<u32>;
}

/// What a control request asks of the accept loop once it is answered.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ControlEvent {
    /// The old generation acknowledged Exit: stop serving.
    Exit,
    /// A dormant generation committed: finish starting and serve sessions.
    Committed,
}

pub(crate) struct Control {
    pub listener: UnixListener,
    socket_path: PathBuf,
    socket_identity: (u64, u64),
    shared: Arc<Shared>,
}

struct Shared {
    app: SharedApp,
    config: AppConfig,
    /// This daemon's build, as its handshake reports it.
    build: String,
    processes: Option<Arc<dyn SwapProcesses>>,
    state: StdMutex<State>,
    /// Serializes the requests that change the swap, so a drain's end never
    /// runs beside a reopen or a commit. Status, Inspect and Ready skip it.
    serial: tokio::sync::Mutex<()>,
    events: mpsc::UnboundedSender<ControlEvent>,
}

struct State {
    dormant: bool,
    generation: u64,
    drained: Option<u64>,
    engine_epoch: Option<u64>,
    certificate: Option<Checkpoint>,
    identity: Identity,
    exiting: bool,
    /// The supervisor carrying out this generation's swap, watched from its
    /// start until the swap exits, reopens or commits.
    supervisor: Option<Watched>,
    next_watch: u64,
    /// A dormant generation watches the supervisor that polls its
    /// readiness, once: if it dies before commit, the generation settles
    /// the journal and commits itself, as a recovery would.
    watching_start: bool,
    /// The swap this daemon drains or hands over.
    swap: Option<Swap>,
    /// How the swap that started this daemon ended, for the calls parked
    /// on it, until the commit finished starting.
    parked: Option<rb_engine::ParkedOutcome>,
}

struct Swap {
    generation: u64,
    candidate: VerifiedCandidate,
    kind: SwapKind,
    requested_by: Vec<SwapRequester>,
    /// The sessions whose own candidate a newer request replaced, told so
    /// with the outcome.
    superseded: Vec<String>,
    /// Stops the drain: the owner cancelled.
    cancel: CancellationToken,
    /// The drain is over and the supervisor runs.
    handing: bool,
    events: broadcast::Sender<SwapEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Watched {
    generation: u64,
    pid: u32,
    token: u64,
}

impl Control {
    pub async fn open(
        config: &AppConfig,
        app: &SharedApp,
        build: &str,
        processes: Option<Arc<dyn SwapProcesses>>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<ControlEvent>)> {
        let root = config.paths.data_dir.join("handoff");
        let journal: Option<Journal> = read_json(&root.join("journal.json"))?;
        let requested = std::env::var("RUSTBUCKET_HANDOFF_GENERATION")
            .ok()
            .map(|g| g.parse::<u64>())
            .transpose()?;
        let executable = std::env::current_exe()?;
        // Ordinary startup only needs the listener. Hash on inspection unless
        // a transaction already requires executable attestation.
        let sha256 = if journal.is_some() || requested.is_some() {
            executable_sha256()?.to_owned()
        } else {
            String::new()
        };
        let mut certificate = None;
        let mut generation = 0;
        if let Some(ref j) = journal {
            generation = j.generation;
            if let Some(requested) = requested {
                ensure!(requested == j.generation, "stale dormant launch");
                let binary = if j.phase == Phase::Rollback {
                    &j.old
                } else {
                    &j.candidate
                };
                ensure!(binary.sha256 == sha256, "dormant binary mismatch");
                let actual = checkpoint(&config.paths.sessions_dir)?;
                ensure!(
                    j.checkpoint.as_ref() == Some(&actual),
                    "checkpoint changed before dormant start"
                );
                certificate = Some(actual);
            } else {
                let active = match j.phase {
                    Phase::Committed => &j.candidate,
                    Phase::RolledBack | Phase::Aborted => &j.old,
                    _ => bail!(
                        "activation incomplete; run rustbucket serve handoff recover in an owner terminal"
                    ),
                };
                ensure!(
                    sha256 == active.sha256,
                    "stale daemon executable; launch retained active binary"
                );
            }
        } else {
            ensure!(requested.is_none(), "dormant launch without journal");
        }
        if requested.is_none()
            && let Some(j) = &journal
            && matches!(j.phase, Phase::Committed | Phase::RolledBack)
            && let Err(error) = app
                .record_handoff_continuation(
                    j.generation,
                    (j.phase == Phase::RolledBack).then(|| {
                        j.failure
                            .as_deref()
                            .unwrap_or("reload rolled back to the previous executable")
                    }),
                )
                .await
        {
            // A note the sessions miss is not worth refusing to start.
            tracing::warn!(error = %format!("{error:#}"), "handoff continuation not recorded");
        }
        let engine_epoch = if requested.is_some() {
            Some(
                app.dormant_handoff_epoch()
                    .context("candidate engine was not built dormant")?,
            )
        } else {
            None
        };
        let path = socket_path(&config.socket_path);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                ensure!(
                    metadata.file_type().is_socket(),
                    "control path is not a socket"
                );
                ensure!(
                    metadata.uid() == unsafe { libc::geteuid() },
                    "control socket has a different owner"
                );
                match tokio::time::timeout(Duration::from_millis(250), UnixStream::connect(&path))
                    .await
                {
                    Ok(Err(error))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                        ) =>
                    {
                        std::fs::remove_file(&path)?;
                    }
                    Ok(Err(error)) => return Err(error.into()),
                    _ => bail!("control socket is already in use"),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let metadata = std::fs::metadata(&path)?;
        let (events, receiver) = mpsc::unbounded_channel();
        let state = State {
            dormant: requested.is_some(),
            generation,
            drained: requested,
            engine_epoch,
            certificate,
            exiting: false,
            identity: Identity {
                pid: std::process::id(),
                executable,
                sha256,
                protocol: rb_ipc::PROTOCOL_VERSION,
                generation,
                dormant: requested.is_some(),
                build: build.to_string(),
            },
            supervisor: None,
            next_watch: 0,
            watching_start: false,
            swap: None,
            parked: None,
        };
        let shared = Arc::new(Shared {
            app: app.clone(),
            config: config.clone(),
            build: build.to_string(),
            processes,
            state: StdMutex::new(state),
            serial: tokio::sync::Mutex::new(()),
            events,
        });
        app.set_swap_host(Arc::new(EngineHost(Arc::downgrade(&shared))));
        Ok((
            Self {
                listener,
                socket_path: path,
                socket_identity: (metadata.dev(), metadata.ino()),
                shared,
            },
            receiver,
        ))
    }

    pub fn dormant(&self) -> bool {
        self.shared.state().dormant
    }

    /// The swap generation this daemon runs as.
    pub fn generation(&self) -> u64 {
        self.shared.state().generation
    }

    /// Ordinary shutdown must not save over this daemon's sessions: it is
    /// exiting for a successor, has not committed, or attested a checkpoint
    /// that a successor or a rollback starts from.
    pub fn checkpoint_is_final(&self) -> bool {
        let s = self.shared.state();
        s.exiting || s.dormant || s.certificate.is_some()
    }

    /// Answer one control connection in its own task.
    pub fn serve(&self, stream: UnixStream) {
        let shared = self.shared.clone();
        tokio::spawn(async move {
            if let Err(error) = shared.handle(stream).await {
                tracing::warn!(error = %format!("{error:#}"), "control request refused");
            }
        });
    }

    /// The commit finished starting this daemon: continue the calls parked
    /// on the swap that started it.
    pub async fn after_commit(&self) {
        let parked = self.shared.state().parked.take();
        continue_parked(
            &self.shared.app,
            parked.unwrap_or_else(rb_engine::ParkedOutcome::stale),
        );
    }

    /// At an ordinary start: answer the calls parked before it. When the
    /// last swap ended (its journal is final) and this daemon is what it
    /// left, its calls get its outcome: a daemon that crashed after a commit
    /// and before it answered them did move.
    pub fn settle_stale_parks(&self) {
        let app = self.shared.app.clone();
        let known = journal_outcome(self.shared.data());
        tokio::spawn(async move {
            match app.settle_stale_parks(known.as_ref()).await {
                Ok(0) => {}
                Ok(settled) => tracing::info!(settled, "stale parked calls answered at start"),
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "stale parked calls were not answered")
                }
            }
        });
    }

    /// Apply a pending update at the daemon's idle windows, for as long as
    /// the control server lives.
    pub fn watch_pending(&self) {
        let shared = Arc::downgrade(&self.shared);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(IDLE_POLL).await;
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                shared.apply_pending().await;
            }
        });
    }
}

/// The engine's way to the swaps: `selfdev_reload` asks through it. Weak,
/// so the engine never keeps the control server alive.
struct EngineHost(std::sync::Weak<Shared>);

#[async_trait::async_trait]
impl rb_engine::SwapHost for EngineHost {
    fn cancel_swap(&self, generation: Option<u64>) -> Result<()> {
        let shared = self.0.upgrade().context("this daemon is shutting down")?;
        let generation = match generation {
            Some(generation) => generation,
            None => shared
                .state()
                .swap
                .as_ref()
                .map(|swap| swap.generation)
                .context("no daemon swap is in progress")?,
        };
        match shared.cancel(generation)? {
            Response::Refused(refusal) => Err(refusal.into()),
            _ => Ok(()),
        }
    }

    async fn request_selfdev(&self, request: rb_engine::SelfdevRequest) -> Result<u64> {
        let shared = self.0.upgrade().context("this daemon is shutting down")?;
        let requester = SwapRequester::Session {
            session_id: request.session_id.clone(),
            call_id: request.call_id.clone(),
        };
        let mut candidate = shared.describe(&request.binary).await?;
        ensure!(
            candidate.sha256 == request.sha256,
            "the binary changed while it was checked; build again"
        );
        candidate.provenance = request.provenance;
        let (generation, _) = shared
            .request(candidate, SwapKind::Selfdev, requester)
            .await?;
        Ok(generation)
    }
}

fn refused(blocker: Blocker, message: impl Into<String>) -> Result<Response> {
    Ok(Response::Refused(Refusal::new(blocker, message)))
}

/// Whether process `pid` carries the tool marker of the daemon on `data`:
/// the daemon started it, for a tool, a hook or a job. A marker of another
/// data dir is an agent driving a daemon of its own, which is allowed.
pub(crate) fn started_by_daemon(pid: i32, data: &Path) -> bool {
    let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    let prefix = format!("{TOOL_MARKER}=");
    environ.split(|byte| *byte == 0).any(|entry| {
        let Some(value) = entry.strip_prefix(prefix.as_bytes()) else {
            return false;
        };
        let marked = Path::new(std::ffi::OsStr::from_bytes(value));
        !value.is_empty()
            && (marked == data
                || std::fs::canonicalize(marked).ok() == std::fs::canonicalize(data).ok())
    })
}

impl Shared {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn data(&self) -> &Path {
        &self.config.paths.data_dir
    }

    async fn handle(self: &Arc<Self>, mut stream: UnixStream) -> Result<()> {
        let peer = stream.peer_cred()?;
        ensure!(
            peer.uid() == unsafe { libc::geteuid() },
            "wrong control uid"
        );
        use tokio::io::AsyncReadExt;
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_secs(3),
            BufReader::new((&mut stream).take(64 * 1024)).read_line(&mut line),
        )
        .await??;
        ensure!(line.len() < 64 * 1024, "control request too large");
        let request: Request = serde_json::from_str(&line)?;
        if request.changes_daemon()
            && peer
                .pid()
                .is_some_and(|pid| started_by_daemon(pid, self.data()))
        {
            let refusal = Response::Refused(Refusal::new(
                Blocker::Refused,
                "refused: this runs inside a process the daemon started. Only the owner moves \
                 the daemon, from a terminal (`rustbucket update`); a self-dev session's agent \
                 uses its selfdev_reload tool",
            ));
            return write_response(&mut stream, &refusal).await;
        }
        let result = match request {
            Request::Swap(swap) => return self.serve_swap(stream, swap).await,
            Request::Watch => return self.serve_watch(stream).await,
            request => self.dispatch(request, peer.pid()).await,
        };
        let (response, event) = match result {
            Ok(answer) => answer,
            Err(error) => (
                match Refusal::of(&error) {
                    Some(refusal) => Response::Refused(refusal.clone()),
                    None => Response::Error(format!("{error:#}")),
                },
                None,
            ),
        };
        let written = write_response(&mut stream, &response).await;
        // An accepted Exit stands even when its supervisor stopped reading.
        if let Some(event) = event {
            let _ = self.events.send(event);
        }
        written
    }

    async fn dispatch(
        self: &Arc<Self>,
        request: Request,
        peer: Option<i32>,
    ) -> Result<(Response, Option<ControlEvent>)> {
        let response = match request {
            Request::Status => self.status(),
            Request::Inspect => self.inspect().await,
            Request::Ready { generation } => {
                self.watch_starting_supervisor(generation, peer);
                self.ready(generation)
            }
            Request::Handshake { generation, hello } => self.handshake(generation, &hello).await,
            request => {
                let _serial = self.serial.lock().await;
                match request {
                    Request::Cancel { generation } => self.cancel(generation),
                    Request::Drain { generation } => self.drained(generation, peer).await,
                    Request::Checkpoint { generation } => self.checkpoint(generation).await,
                    Request::Reopen { generation } => self.reopen(generation).await,
                    Request::Exit {
                        generation,
                        to_build,
                    } => {
                        {
                            let s = self.state();
                            ensure!(
                                s.drained == Some(generation),
                                "exit requires fenced generation"
                            );
                        }
                        // Every client hears where the daemon goes before the
                        // connection drops, and keeps its screen.
                        self.app.announce_restart(to_build).await;
                        tokio::time::sleep(RESTART_NOTICE).await;
                        let mut s = self.state();
                        s.exiting = true;
                        s.supervisor = None;
                        return Ok((Response::Ok, Some(ControlEvent::Exit)));
                    }
                    Request::Commit { generation } => {
                        return self.commit(generation).await;
                    }
                    Request::Status
                    | Request::Inspect
                    | Request::Ready { .. }
                    | Request::Handshake { .. }
                    | Request::Swap(_)
                    | Request::Watch => {
                        unreachable!("answered without the serial lock")
                    }
                }
            }
        };
        Ok((response?, None))
    }

    fn status(&self) -> Result<Response> {
        let s = self.state();
        Ok(Response::Status(Status {
            pid: s.identity.pid,
            protocol: s.identity.protocol,
            generation: s.generation,
            dormant: s.dormant,
            fenced: s.engine_epoch.is_some(),
            draining: s.swap.is_some() && !s.dormant && !s.exiting,
            supervisor: s.supervisor.map(|watched| watched.pid),
        }))
    }

    async fn inspect(&self) -> Result<Response> {
        if self.state().identity.sha256.is_empty() {
            // Hashing a debug binary takes a while: never under the lock.
            let digest =
                tokio::task::spawn_blocking(|| executable_sha256().map(str::to_owned)).await??;
            self.state().identity.sha256 = digest;
        }
        let s = self.state();
        Ok(Response::Identity(Identity {
            pid: s.identity.pid,
            executable: s.identity.executable.clone(),
            sha256: s.identity.sha256.clone(),
            protocol: s.identity.protocol,
            generation: s.generation,
            dormant: s.dormant,
            build: s.identity.build.clone(),
        }))
    }

    fn ready(&self, generation: u64) -> Result<Response> {
        // A config an ordinary start loads with is reported here, not a
        // reason to refuse readiness.
        let diagnostics = self.app.startup_diagnostics();
        let s = self.state();
        ensure!(s.generation == generation, "readiness generation mismatch");
        Ok(Response::Ready(Ready {
            generation,
            binary_sha256: s.identity.sha256.clone(),
            protocol: s.identity.protocol,
            checkpoint: s.certificate.clone().context("no checkpoint certificate")?,
            diagnostics,
        }))
    }

    /// The ready gate's handshake: answer `hello` as the session socket
    /// would answer a client's.
    async fn handshake(&self, generation: u64, hello: &str) -> Result<Response> {
        ensure!(
            self.state().generation == generation,
            "handshake generation mismatch"
        );
        match crate::connection::handshake(&self.app, &self.build, hello).await {
            Ok((welcome, ..)) => Ok(Response::Welcome(welcome)),
            Err(refusal) => bail!("the handshake failed: {}", refusal.trim()),
        }
    }

    /// The candidate at `binary`, as its identity probe describes it, when
    /// a swap may move onto it.
    async fn describe(&self, binary: &Path) -> Result<VerifiedCandidate> {
        let processes = self
            .processes
            .clone()
            .context("this daemon cannot start a supervisor")?;
        let binary = std::fs::canonicalize(binary)
            .with_context(|| format!("no such binary: {}", binary.display()))?;
        let candidate = processes.describe(&binary).await?;
        let path = binary.clone();
        let sha256 = tokio::task::spawn_blocking(move || binary_sha256(&path)).await??;
        ensure!(
            sha256 == candidate.sha256,
            "the candidate's identity does not match its bytes"
        );
        if candidate.protocol != rb_ipc::PROTOCOL_VERSION {
            return Err(Refusal::new(
                Blocker::Refused,
                format!(
                    "{} speaks protocol {}, this daemon {}: its clients could not reconnect. Restart instead: `rustbucket serve restart`",
                    binary.display(),
                    candidate.protocol,
                    rb_ipc::PROTOCOL_VERSION
                ),
            )
            .into());
        }
        if candidate.reversible_checkpoint_format != FORMAT {
            return Err(Refusal::new(
                Blocker::Refused,
                format!(
                    "{} reads checkpoint format {}, this daemon writes {FORMAT}",
                    binary.display(),
                    candidate.reversible_checkpoint_format
                ),
            )
            .into());
        }
        let running =
            tokio::task::spawn_blocking(|| executable_sha256().map(str::to_owned)).await??;
        if running == candidate.sha256 {
            return Err(Refusal::new(
                Blocker::Refused,
                format!(
                    "the daemon already runs this binary (sha256 {}); nothing to move to",
                    candidate.sha256
                ),
            )
            .into());
        }
        Ok(candidate)
    }

    /// Start a swap onto `candidate`, or join the one that drains. Returns
    /// the swap's generation and its event stream.
    async fn request(
        self: &Arc<Self>,
        candidate: VerifiedCandidate,
        kind: SwapKind,
        requester: SwapRequester,
    ) -> Result<(u64, broadcast::Receiver<SwapEvent>)> {
        let _serial = self.serial.lock().await;
        let joined = {
            let mut s = self.state();
            ensure!(!s.dormant, "this daemon is starting after a swap");
            ensure!(!s.exiting, "this daemon is exiting for a swap");
            match s.swap.as_mut() {
                Some(swap) if swap.handing => {
                    return Err(Refusal::new(
                        Blocker::HandoffBusy,
                        "a swap is switching the daemon now; ask again once it ends",
                    )
                    .into());
                }
                // Only a request of the same kind joins: an update and a
                // self-dev reload restore different things on a rollback.
                Some(swap)
                    if std::mem::discriminant(&swap.kind) != std::mem::discriminant(&kind) =>
                {
                    return Err(Refusal::new(
                        Blocker::HandoffBusy,
                        format!(
                            "another kind of daemon swap (to {}) is draining; ask again once it ends, or /swap cancel it",
                            swap.candidate.build
                        ),
                    )
                    .into());
                }
                Some(swap) => {
                    // The newest candidate wins. The sessions that asked
                    // for another one hear that it was superseded.
                    if swap.candidate.sha256 != candidate.sha256 {
                        for earlier in &swap.requested_by {
                            if let SwapRequester::Session { session_id, .. } = earlier
                                && !swap.superseded.contains(session_id)
                            {
                                swap.superseded.push(session_id.clone());
                            }
                        }
                    }
                    if let SwapRequester::Session { session_id, .. } = &requester {
                        swap.superseded.retain(|id| id != session_id);
                    }
                    if !swap.requested_by.contains(&requester) {
                        swap.requested_by.push(requester.clone());
                    }
                    swap.candidate = candidate.clone();
                    swap.kind = kind.clone();
                    Some((swap.generation, swap.events.subscribe()))
                }
                None => None,
            }
        };
        if let Some((generation, events)) = joined {
            self.publish(self.requested_event()).await;
            return Ok((generation, events));
        }
        if let Some(refusal) = self.settle_unfinished_journal()? {
            return Err(refusal.into());
        }
        if let Some(refusal) = self.app.handoff_preflight().await {
            return Err(refusal.into());
        }
        let generation = read_json::<Journal>(&self.data().join("handoff/journal.json"))?
            .map_or(Some(1), |j| j.generation.checked_add(1))
            .context("generation exhausted")?;
        let epoch = self.app.begin_swap()?;
        self.app.expect_parked_outcome(generation);
        let (events, receiver) = broadcast::channel(64);
        let cancel = CancellationToken::new();
        self.state().swap = Some(Swap {
            generation,
            candidate,
            kind,
            requested_by: vec![requester],
            superseded: Vec::new(),
            cancel: cancel.clone(),
            handing: false,
            events,
        });
        self.publish(self.requested_event()).await;
        let shared = self.clone();
        tokio::spawn(async move { shared.drain(generation, epoch, cancel).await });
        Ok((generation, receiver))
    }

    fn requested_event(&self) -> SwapEvent {
        let s = self.state();
        let swap = s.swap.as_ref().expect("a swap");
        SwapEvent::Requested {
            generation: swap.generation,
            from_build: self.build.clone(),
            to_build: swap.candidate.build.clone(),
            provenance: swap.kind.provenance(&swap.candidate),
            requested_by: swap.requested_by.clone(),
        }
    }

    /// Tell the sessions' clients and every watcher of the swap.
    async fn publish(&self, event: SwapEvent) {
        let watchers = self.state().swap.as_ref().map(|swap| swap.events.clone());
        if let Some(watchers) = watchers {
            let _ = watchers.send(event.clone());
        }
        self.app.broadcast_swap(event).await;
    }

    /// The drain of a swap: no timeout, the wait set told on change and
    /// every tick. Once it is over the supervisor starts.
    async fn drain(self: Arc<Self>, generation: u64, epoch: u64, cancel: CancellationToken) {
        let tick = Duration::from_secs(self.app.swap_options().tick);
        let (waits, mut waiting) = mpsc::unbounded_channel::<(Vec<WaitItem>, Duration)>();
        let publisher = {
            let shared = self.clone();
            tokio::spawn(async move {
                while let Some((wait, elapsed)) = waiting.recv().await {
                    shared
                        .publish(SwapEvent::Waiting {
                            generation,
                            wait,
                            elapsed_ms: elapsed.as_millis() as u64,
                        })
                        .await;
                }
            })
        };
        let drained = tokio::select! {
            result = self.app.drain_swap(epoch, tick, move |wait, elapsed| {
                let _ = waits.send((wait, elapsed));
            }) => result,
            () = cancel.cancelled() => Err(Refusal::new(
                Blocker::Cancelled,
                "the owner stopped waiting; the daemon keeps running",
            ).into()),
        };
        let _ = publisher.await;
        self.after_drain(generation, epoch, drained).await;
    }

    /// The drain ended: hand over, or end the swap here. A cancel that came
    /// after the drain finished, before the supervisor started, still wins.
    async fn after_drain(self: &Arc<Self>, generation: u64, epoch: u64, drained: Result<()>) {
        let _serial = self.serial.lock().await;
        match drained {
            Ok(()) => {
                if let Err(error) = self.hand_over(generation, epoch).await {
                    // A cancel that came while the drain finished wins: the
                    // owner was told the swap stops.
                    let cancelled =
                        Refusal::of(&error).is_some_and(|r| r.blocker == Blocker::Cancelled);
                    if !cancelled {
                        tracing::error!(error = %format!("{error:#}"), "the swap's supervisor did not start");
                        self.app.set_handoff_failure(format!("{error:#}"));
                    }
                    if let Err(reopen) = self.app.reopen_handoff(epoch) {
                        tracing::warn!(%reopen, "handoff fence was already open");
                    }
                    {
                        let mut s = self.state();
                        s.engine_epoch = None;
                        s.drained = None;
                        s.certificate = None;
                    }
                    let event = if cancelled {
                        SwapEvent::Cancelled {
                            generation,
                            reason: format!("{error:#}"),
                        }
                    } else {
                        SwapEvent::RolledBack {
                            generation,
                            phase: SwapPhase::Supervisor,
                            reason: format!("{error:#}"),
                            log_tail: Vec::new(),
                        }
                    };
                    self.end(event, cancelled).await;
                }
            }
            Err(error) => {
                let cancelled =
                    Refusal::of(&error).is_some_and(|r| r.blocker == Blocker::Cancelled);
                let reason = format!("{error:#}");
                let event = if cancelled {
                    SwapEvent::Cancelled { generation, reason }
                } else {
                    SwapEvent::RolledBack {
                        generation,
                        phase: SwapPhase::Drain,
                        reason,
                        log_tail: Vec::new(),
                    }
                };
                self.end(event, cancelled).await;
            }
        }
    }

    /// The drain is over: write the plan and start the supervisor.
    async fn hand_over(self: &Arc<Self>, generation: u64, epoch: u64) -> Result<()> {
        let clients = self.app.interactive_clients().await;
        let (plan, to_build) = {
            let mut s = self.state();
            // Under the same lock `cancel` checks `handing`: a cancel either
            // came first and stops the swap here, or finds it handing over.
            if s.swap
                .as_ref()
                .is_some_and(|swap| swap.cancel.is_cancelled())
            {
                return Err(Refusal::new(
                    Blocker::Cancelled,
                    "the owner stopped waiting; the daemon keeps running",
                )
                .into());
            }
            s.engine_epoch = Some(epoch);
            s.drained = Some(generation);
            let swap = s.swap.as_mut().context("no swap")?;
            swap.handing = true;
            (
                SwapPlan {
                    generation,
                    candidate: swap.candidate.clone(),
                    kind: swap.kind.clone(),
                    from_build: self.build.clone(),
                    requested_by: swap.requested_by.clone(),
                    superseded: swap.superseded.clone(),
                    clients,
                },
                swap.candidate.build.clone(),
            )
        };
        let path = plan_path(self.data());
        write_json(&path, &plan)?;
        let _ = std::fs::remove_file(outcome_path(self.data()));
        let processes = self
            .processes
            .clone()
            .context("this daemon cannot start a supervisor")?;
        let pid = processes.start_supervisor(&path)?;
        // Watched from now on, not only from its first request: one that
        // dies before it reaches the daemon must not leave it fenced.
        self.watch_supervisor(generation, pid);
        // Only now: `rustbucket update` stops reading the stream at Switching
        // and waits for the outcome file.
        self.publish(SwapEvent::Switching {
            generation,
            to_build,
        })
        .await;
        Ok(())
    }

    /// The swap ended in this daemon, which keeps running: tell everyone,
    /// answer the parked calls and keep an update pending when the owner
    /// cancelled it.
    async fn end(self: &Arc<Self>, event: SwapEvent, cancelled: bool) {
        self.publish(event.clone()).await;
        let swap = self.state().swap.take();
        // `rustbucket update` past Switching waits for an outcome file; a
        // supervisor that failed before it wrote one leaves it to this one.
        if let SwapEvent::RolledBack {
            generation,
            phase,
            reason,
            log_tail,
        } = &event
        {
            let outcome = SwapOutcome {
                generation: *generation,
                committed: false,
                phase: *phase,
                reason: reason.clone(),
                log_tail: log_tail.clone(),
                sessions_kept: 0,
                clients: 0,
            };
            let path = outcome_path(self.data());
            let written = read_json::<SwapOutcome>(&path)
                .ok()
                .flatten()
                .is_some_and(|outcome| outcome.generation == *generation);
            if !written && let Err(error) = write_json(&path, &outcome) {
                tracing::warn!(%error, "the swap's outcome was not written");
            }
        }
        // Only the binary the installer record names waits for an idle
        // window (`pending_candidate`): `rustbucket update` tells the owner
        // to run it again for any other.
        if cancelled
            && let Some(swap) = &swap
            && let SwapKind::Update { install, .. } | SwapKind::Rollback { install } = &swap.kind
            && installer_names(self.data(), install)
        {
            let pending = PendingSwap {
                request: SwapRequest {
                    binary: install.clone(),
                    kind: swap.kind.clone(),
                },
                sha256: swap.candidate.sha256.clone(),
                since: rb_schema::transcript::now_unix(),
            };
            if let Err(error) = write_json(&pending_path(self.data()), &pending) {
                tracing::warn!(%error, "the cancelled update is not pending");
            }
        }
        let mut outcome = parked_outcome(&event, None);
        if let Some(swap) = &swap {
            outcome.superseded(&swap.superseded, &swap.candidate.build);
        }
        continue_parked(&self.app, outcome);
    }

    /// The owner stopped waiting for the drain.
    fn cancel(&self, generation: u64) -> Result<Response> {
        let s = self.state();
        match s.swap.as_ref() {
            Some(swap) if swap.generation == generation && !swap.handing => {
                swap.cancel.cancel();
                Ok(Response::Ok)
            }
            Some(swap) if swap.generation == generation => refused(
                Blocker::HandoffBusy,
                "the swap is switching the daemon already; it can no longer be cancelled",
            ),
            _ => refused(
                Blocker::Other,
                format!("no swap of generation {generation} drains"),
            ),
        }
    }

    /// `rustbucket update`: move onto the installed binary, streaming the
    /// swap's events until it switches or ends.
    async fn serve_swap(
        self: &Arc<Self>,
        mut stream: UnixStream,
        request: SwapRequest,
    ) -> Result<()> {
        let started = match self.describe(&request.binary).await {
            Ok(candidate) => {
                self.request(candidate, request.kind, SwapRequester::Cli)
                    .await
            }
            Err(error) => Err(error),
        };
        let mut events = match started {
            Ok((_, events)) => events,
            Err(error) => {
                let response = match Refusal::of(&error) {
                    Some(refusal) => Response::Refused(refusal.clone()),
                    None => Response::Error(format!("{error:#}")),
                };
                return write_response(&mut stream, &response).await;
            }
        };
        // The receiver subscribed before `request` published Requested, so
        // the stream starts with it.
        self.stream_events(stream, &mut events).await
    }

    /// Hear the current swap's events.
    async fn serve_watch(self: &Arc<Self>, mut stream: UnixStream) -> Result<()> {
        let subscribed = self
            .state()
            .swap
            .as_ref()
            .map(|swap| swap.events.subscribe());
        let Some(mut events) = subscribed else {
            return write_response(&mut stream, &Response::Ok).await;
        };
        self.stream_events(stream, &mut events).await
    }

    async fn stream_events(
        &self,
        mut stream: UnixStream,
        events: &mut broadcast::Receiver<SwapEvent>,
    ) -> Result<()> {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    return write_response(&mut stream, &Response::Ok).await;
                }
            };
            let last = match &event {
                SwapEvent::Switching { .. } | SwapEvent::Committed { .. } => Some(Response::Ok),
                SwapEvent::Cancelled { reason, .. } => Some(Response::Refused(Refusal::new(
                    Blocker::Cancelled,
                    reason.clone(),
                ))),
                SwapEvent::RolledBack { reason, .. } => Some(Response::Error(reason.clone())),
                _ => None,
            };
            write_response(&mut stream, &Response::Event(event)).await?;
            if let Some(last) = last {
                return write_response(&mut stream, &last).await;
            }
        }
    }

    /// A pending update waits for an idle window: start its swap once the
    /// daemon has been idle for `rb.opt.update.idle`.
    async fn apply_pending(self: &Arc<Self>) {
        let path = pending_path(self.data());
        let pending = match read_json::<PendingSwap>(&path) {
            Ok(Some(pending)) => pending,
            Ok(None) => return,
            Err(error) => {
                tracing::info!(error = %format!("{error:#}"), "dropping a pending update that does not parse");
                let _ = std::fs::remove_file(&path);
                return;
            }
        };
        {
            let s = self.state();
            if s.swap.is_some() || s.dormant || s.exiting {
                return;
            }
        }
        let idle = Duration::from_secs(self.app.update_options().idle);
        if self
            .app
            .idle_for()
            .await
            .is_none_or(|idle_for| idle_for < idle)
        {
            return;
        }
        let started = match self.pending_candidate(&pending).await {
            Ok(candidate) => {
                self.request(candidate, pending.request.kind, SwapRequester::Idle)
                    .await
            }
            Err(error) => Err(error),
        };
        match started {
            // In progress: a cancel writes it again.
            Ok(_) => {
                let _ = std::fs::remove_file(&path);
            }
            // The daemon runs it already, or it can never move onto it.
            Err(error) if Refusal::of(&error).is_some_and(|r| r.blocker == Blocker::Refused) => {
                tracing::info!(error = %format!("{error:#}"), "dropping the pending update");
                let _ = std::fs::remove_file(&path);
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "the pending update waits")
            }
        }
    }

    /// The candidate a pending update moves onto, once the file passes:
    /// an update or a rollback, of the binary the installer record names,
    /// whose bytes still have the sha256 written when it was staged. Any
    /// other file is refused for good (`Blocker::Refused`), and dropped.
    async fn pending_candidate(&self, pending: &PendingSwap) -> Result<VerifiedCandidate> {
        let refuse = |why: String| -> anyhow::Error { Refusal::new(Blocker::Refused, why).into() };
        let install = match &pending.request.kind {
            SwapKind::Update { install, .. } | SwapKind::Rollback { install } => install,
            SwapKind::Selfdev => {
                return Err(refuse(
                    "a pending update is an update or a rollback, not a self-dev swap".into(),
                ));
            }
        };
        if !installer_names(self.data(), &pending.request.binary)
            || !installer_names(self.data(), install)
        {
            return Err(refuse(format!(
                "no installer record names the pending binary {} as the installed one",
                pending.request.binary.display()
            )));
        }
        let candidate = self.describe(&pending.request.binary).await?;
        if candidate.sha256 != pending.sha256 {
            return Err(refuse(format!(
                "{} changed since it was installed (sha256 {}, staged as {})",
                pending.request.binary.display(),
                candidate.sha256,
                pending.sha256
            )));
        }
        Ok(candidate)
    }

    /// Settle a journal an earlier attempt left before the old daemon's
    /// exit, so this attempt's supervisor does not trip over it. Holding the
    /// supervisor lease proves no supervisor is still working on it.
    fn settle_unfinished_journal(&self) -> Result<Option<Refusal>> {
        let root = self.data().join("handoff");
        if !root.join("journal.json").exists() {
            return Ok(None);
        }
        let mut supervisor = match Supervisor::open(&root) {
            Ok(supervisor) => supervisor,
            Err(error) => {
                return Ok(Some(Refusal::new(
                    Blocker::HandoffBusy,
                    format!(
                        "swap refused: another swap supervisor is running ({error:#}); wait for it to finish"
                    ),
                )));
            }
        };
        match supervisor.abort_unfinished(
            None,
            "an earlier swap stopped before the old daemon exited; nothing was replaced",
        )? {
            Unfinished::Settled => Ok(None),
            Unfinished::Aborted(journal) => {
                tracing::warn!(
                    generation = journal.generation,
                    "aborted an unfinished handoff journal"
                );
                Ok(None)
            }
            Unfinished::PastExit(phase) => Ok(Some(Refusal::new(
                Blocker::InterruptedActivation,
                format!(
                    "swap refused: an earlier swap stopped in phase {phase:?}; run `rustbucket serve handoff recover`"
                ),
            ))),
        }
    }

    /// The supervisor's drain: this daemon drained before it started the
    /// supervisor, so there is nothing to wait for.
    async fn drained(self: &Arc<Self>, generation: u64, peer: Option<i32>) -> Result<Response> {
        {
            let s = self.state();
            ensure!(
                !s.dormant && s.drained == Some(generation) && s.engine_epoch.is_some(),
                "generation {generation} has not drained"
            );
        }
        if let Some(pid) = peer {
            self.watch_supervisor(generation, pid as u32);
        }
        Ok(Response::Ok)
    }

    async fn checkpoint(&self, generation: u64) -> Result<Response> {
        let epoch = {
            let s = self.state();
            ensure!(s.drained == Some(generation), "not drained");
            s.engine_epoch.context("engine is not fenced")?
        };
        self.app.flush_handoff(epoch).await?;
        let sessions = self.config.paths.sessions_dir.clone();
        let certificate = tokio::task::spawn_blocking(move || checkpoint(&sessions)).await??;
        self.state().certificate = Some(certificate.clone());
        Ok(Response::Checkpoint(certificate))
    }

    /// The supervisor gave up before this daemon exited: reopen, and tell
    /// everyone why.
    async fn reopen(self: &Arc<Self>, generation: u64) -> Result<Response> {
        {
            let s = self.state();
            ensure!(!s.dormant, "cannot reopen dormant generation");
            ensure!(
                s.drained.is_none() || s.drained == Some(generation),
                "stale reopen"
            );
            // A swap that still drains has no supervisor yet: a reopen is
            // a recover of an older generation, and must not end this one.
            ensure!(
                s.swap
                    .as_ref()
                    .is_none_or(|swap| swap.handing && swap.generation == generation),
                "stale reopen: generation {generation} is not the swap in progress"
            );
        }
        let failure = self
            .journal_failure(generation)
            .unwrap_or_else(|| "the supervisor stopped the swap".into());
        self.app.set_handoff_failure(failure.clone());
        let epoch = {
            let mut s = self.state();
            s.drained = None;
            s.certificate = None;
            s.supervisor = None;
            s.engine_epoch.take()
        };
        if let Some(epoch) = epoch
            && let Err(error) = self.app.reopen_handoff(epoch)
        {
            tracing::warn!(%error, "handoff fence was already open");
        }
        if self.state().swap.is_some() {
            self.end(
                SwapEvent::RolledBack {
                    generation,
                    phase: SwapPhase::Drain,
                    reason: failure,
                    log_tail: Vec::new(),
                },
                false,
            )
            .await;
        }
        Ok(Response::Ok)
    }

    fn journal_failure(&self, generation: u64) -> Option<String> {
        let journal: Journal = read_json(&self.data().join("handoff/journal.json")).ok()??;
        (journal.generation == generation)
            .then_some(journal.failure)
            .flatten()
    }

    async fn commit(&self, generation: u64) -> Result<(Response, Option<ControlEvent>)> {
        let (dormant, epoch) = {
            let s = self.state();
            ensure!(s.generation == generation, "commit generation mismatch");
            (s.dormant, s.engine_epoch)
        };
        if !dormant {
            return Ok((Response::Ok, None));
        }
        let j: Journal =
            read_json(&self.data().join("handoff/journal.json"))?.context("no handoff journal")?;
        ensure!(
            j.generation == generation && matches!(j.phase, Phase::Committed | Phase::RolledBack),
            "no durable commit intent"
        );
        let sha256 = self.state().identity.sha256.clone();
        let committed = j.phase == Phase::Committed;
        ensure!(
            !committed || sha256 == j.candidate.sha256,
            "committed executable does not match candidate"
        );
        let failure = j
            .failure
            .as_deref()
            .unwrap_or("reload rolled back to the previous executable")
            .to_string();
        if !committed {
            self.app.set_handoff_failure(failure.clone());
        }
        let live = live_sessions(self.data());
        let event = if committed {
            SwapEvent::Committed {
                generation,
                from_build: j.old.build.clone(),
                to_build: j.candidate.build.clone(),
                sessions_kept: live.len() as u32,
            }
        } else {
            let outcome = read_json::<SwapOutcome>(&outcome_path(self.data()))
                .ok()
                .flatten()
                .filter(|outcome| outcome.generation == generation);
            SwapEvent::RolledBack {
                generation,
                phase: outcome
                    .as_ref()
                    .map_or(SwapPhase::Start, |outcome| outcome.phase),
                reason: outcome
                    .as_ref()
                    .map_or(failure.clone(), |outcome| outcome.reason.clone()),
                log_tail: outcome.map(|outcome| outcome.log_tail).unwrap_or_default(),
            }
        };
        for id in &live {
            self.app.remember_swap_outcome(id, event.clone());
        }
        let mut outcome = parked_outcome(&event, Some(&j));
        if let Ok(Some(plan)) = read_json::<SwapPlan>(&plan_path(self.data()))
            && plan.generation == generation
        {
            outcome.superseded(&plan.superseded, &plan.candidate.build);
        }
        self.state().parked = Some(outcome);
        self.app
            .record_handoff_continuation(generation, (!committed).then_some(failure.as_str()))
            .await?;
        // Before admission opens: every client reconnects at once, and the
        // one that owned a session's input must get it back.
        self.app.restore_handoff_owners();
        self.app
            .reopen_handoff(epoch.context("engine is not fenced")?)?;
        let mut s = self.state();
        s.engine_epoch = None;
        s.dormant = false;
        s.drained = None;
        Ok((Response::Ok, Some(ControlEvent::Committed)))
    }

    /// Watch the supervisor of `generation` until the swap exits, reopens
    /// or commits. One that dies first aborts the swap: this daemon reopens.
    fn watch_supervisor(self: &Arc<Self>, generation: u64, pid: u32) {
        let token = {
            let mut s = self.state();
            if s.supervisor.is_some_and(|watched| watched.pid == pid) {
                return;
            }
            s.next_watch += 1;
            let token = s.next_watch;
            s.supervisor = Some(Watched {
                generation,
                pid,
                token,
            });
            token
        };
        let watch = match SupervisorWatch::open(pid) {
            Ok(watch) => watch,
            Err(error) => {
                tracing::warn!(%pid, %error, "the swap supervisor is already gone");
                let shared = self.clone();
                tokio::spawn(async move { shared.supervisor_lost(token).await });
                return;
            }
        };
        let shared = self.clone();
        tokio::spawn(async move {
            watch.exited().await;
            shared.supervisor_lost(token).await;
        });
    }

    /// The supervisor that took this daemon's swap exited without exiting
    /// it, reopening it or committing. Abort the swap in its journal,
    /// reopen admission and tell everyone why.
    async fn supervisor_lost(self: &Arc<Self>, token: u64) {
        let _serial = self.serial.lock().await;
        let generation = {
            let s = self.state();
            match s.supervisor {
                Some(watched) if watched.token == token && !s.exiting => watched.generation,
                _ => return,
            }
        };
        let reason = format!(
            "the swap supervisor exited before finishing generation {generation}; the previous daemon kept running"
        );
        if !self.abort_orphaned_journal(generation, &reason) {
            return;
        }
        tracing::warn!(%generation, "swap supervisor exited; reopening");
        self.app.set_handoff_failure(reason.clone());
        let epoch = {
            let mut s = self.state();
            s.supervisor = None;
            s.drained = None;
            s.certificate = None;
            s.engine_epoch.take()
        };
        if let Some(epoch) = epoch
            && let Err(error) = self.app.reopen_handoff(epoch)
        {
            tracing::warn!(%error, "handoff fence was already open");
        }
        self.end(
            SwapEvent::RolledBack {
                generation,
                phase: SwapPhase::Supervisor,
                reason,
                log_tail: Vec::new(),
            },
            false,
        )
        .await;
    }

    /// A dormant generation is polled for readiness by its supervisor.
    /// Watch that process: one that dies before commit would leave this
    /// daemon dormant and the old one gone.
    fn watch_starting_supervisor(self: &Arc<Self>, generation: u64, peer: Option<i32>) {
        {
            let mut s = self.state();
            if !s.dormant || s.watching_start || s.generation != generation {
                return;
            }
            s.watching_start = true;
        }
        let Some(watch) = peer.and_then(|pid| SupervisorWatch::open(pid as u32).ok()) else {
            self.state().watching_start = false;
            return;
        };
        let shared = self.clone();
        tokio::spawn(async move {
            watch.exited().await;
            shared.commit_orphaned_start(generation).await;
        });
    }

    /// The supervisor died while this generation was dormant. Settle the
    /// journal the way `recover` would for a generation that is up and
    /// attested (its binary and checkpoint were checked at open), and
    /// commit, so clients get a daemon back without a manual recover.
    async fn commit_orphaned_start(self: &Arc<Self>, generation: u64) {
        let _serial = self.serial.lock().await;
        let sha256 = {
            let s = self.state();
            if !s.dormant || s.generation != generation {
                return;
            }
            s.identity.sha256.clone()
        };
        let root = self.data().join("handoff");
        let settled = Supervisor::open(&root)
            .and_then(|mut supervisor| supervisor.settle_orphaned_start(generation, &sha256));
        match settled {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(%generation, "dormant generation left for recovery: the journal does not name it");
                return;
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "dormant generation left for recovery");
                return;
            }
        }
        tracing::warn!(%generation, "swap supervisor exited before commit; committing in place");
        match self.commit(generation).await {
            Ok((_, Some(event))) => {
                let _ = self.events.send(event);
            }
            Ok((_, None)) => {}
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "orphaned generation did not commit")
            }
        }
    }

    /// Mark `generation`'s journal Aborted for a supervisor that died. The
    /// supervisor lease proves it is gone. False when another supervisor
    /// holds the lease: a recovery took over, and its Reopen settles this.
    fn abort_orphaned_journal(&self, generation: u64, reason: &str) -> bool {
        let root = self.data().join("handoff");
        match Supervisor::open(&root) {
            Ok(mut supervisor) => {
                if let Err(error) = supervisor.abort_unfinished(Some(generation), reason) {
                    tracing::warn!(error = %format!("{error:#}"), "handoff journal not aborted");
                }
                true
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "supervisor lease is held; leaving the handoff to it");
                false
            }
        }
    }
}

/// The sessions the daemon before a swap had live.
fn live_sessions(data: &Path) -> Vec<String> {
    read_json::<Vec<String>>(&data.join("handoff/live-sessions.json"))
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// What a call parked on a swap reads when the swap ended with `event`.
/// How the swap the journal names ended, for its parked calls, when the
/// journal is final and the plan is of the same generation.
fn journal_outcome(data: &Path) -> Option<rb_engine::ParkedOutcome> {
    let journal: Journal = read_json(&data.join("handoff/journal.json")).ok()??;
    let plan: SwapPlan = read_json(&plan_path(data)).ok()??;
    let generation = journal.generation;
    if plan.generation != generation {
        return None;
    }
    let event = match journal.phase {
        Phase::Committed => SwapEvent::Committed {
            generation,
            from_build: journal.old.build.clone(),
            to_build: journal.candidate.build.clone(),
            sessions_kept: live_sessions(data).len() as u32,
        },
        Phase::RolledBack | Phase::Aborted => {
            let outcome = read_json::<SwapOutcome>(&outcome_path(data))
                .ok()
                .flatten()
                .filter(|outcome| outcome.generation == generation);
            SwapEvent::RolledBack {
                generation,
                phase: outcome.as_ref().map_or(SwapPhase::Start, |o| o.phase),
                reason: outcome.as_ref().map_or_else(
                    || {
                        journal
                            .failure
                            .clone()
                            .unwrap_or_else(|| "the swap did not finish".into())
                    },
                    |o| o.reason.clone(),
                ),
                log_tail: outcome.map(|o| o.log_tail).unwrap_or_default(),
            }
        }
        _ => return None,
    };
    let mut outcome = parked_outcome(&event, Some(&journal));
    outcome.superseded(&plan.superseded, &plan.candidate.build);
    Some(outcome)
}

fn parked_outcome(event: &SwapEvent, journal: Option<&Journal>) -> rb_engine::ParkedOutcome {
    parked_text(event, journal).of(event.generation())
}

fn parked_text(event: &SwapEvent, journal: Option<&Journal>) -> rb_engine::ParkedOutcome {
    match event {
        SwapEvent::Committed {
            to_build,
            sessions_kept,
            ..
        } => {
            let mut text = format!("Reload complete. The daemon now runs {to_build}");
            if let Some(journal) = journal {
                text.push_str(&format!(
                    " (sha256 {}). {sessions_kept} session(s) kept. The previous binary is retained at {}.",
                    journal.candidate.sha256,
                    journal.old.path.display()
                ));
                if !journal.diagnostics.is_empty() {
                    text.push_str(&format!(
                        " The config loaded with problems an ordinary start also tolerates: {}.",
                        journal.diagnostics.join("; ")
                    ));
                }
            } else {
                text.push('.');
            }
            rb_engine::ParkedOutcome::new(text, false)
        }
        SwapEvent::RolledBack {
            phase,
            reason,
            log_tail,
            ..
        } => {
            let phase = match phase {
                SwapPhase::Drain => "drain",
                SwapPhase::Start => "start",
                SwapPhase::Supervisor => "supervisor",
            };
            let mut text = format!(
                "Reload failed in the {phase} phase: {reason}. The previous daemon keeps running."
            );
            if !log_tail.is_empty() {
                text.push_str("\nThe new daemon's log ends with:\n");
                text.push_str(&log_tail.join("\n"));
            }
            rb_engine::ParkedOutcome::new(text, true)
        }
        SwapEvent::Cancelled { reason, .. } => {
            rb_engine::ParkedOutcome::new(format!("Reload cancelled: {reason}."), true)
        }
        _ => rb_engine::ParkedOutcome::new("The reload ended without an outcome.", true),
    }
}

/// Answer the parked calls in the background: the engine opens their
/// sessions and continues their turns.
fn continue_parked(app: &SharedApp, outcome: rb_engine::ParkedOutcome) {
    let app = app.clone();
    tokio::spawn(async move {
        match app.finish_parked(&outcome).await {
            Ok(0) => {}
            Ok(continued) => tracing::info!(continued, "parked turns continued after the swap"),
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "parked turns were not continued")
            }
        }
    });
}

async fn write_response(stream: &mut UnixStream, response: &Response) -> Result<()> {
    let mut bytes = serde_json::to_vec(response)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    Ok(())
}

/// A process the daemon waits on through a pidfd: no polling, and no PID
/// reuse, because the descriptor is taken while the peer is known alive.
struct SupervisorWatch {
    fd: tokio::io::unix::AsyncFd<OwnedFd>,
}

impl SupervisorWatch {
    fn open(pid: u32) -> Result<Self> {
        // SAFETY: pidfd_open takes a pid and flags and returns a new fd or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: the syscall returned a fresh descriptor this owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        debug_assert!(fd.as_raw_fd() >= 0);
        Ok(Self {
            fd: tokio::io::unix::AsyncFd::with_interest(fd, tokio::io::Interest::READABLE)?,
        })
    }

    /// Resolves once the process exited.
    async fn exited(&self) {
        // A pidfd polls readable when its process exits, and stays so.
        let _ = self.fd.readable().await;
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.socket_path)
            && (metadata.dev(), metadata.ino()) == self.socket_identity
        {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

#[cfg(test)]
mod tests;
