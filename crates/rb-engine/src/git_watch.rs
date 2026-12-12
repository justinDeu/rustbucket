//! The git state of each session's working directory, kept up to date for the
//! status line.
//!
//! Every top-level session has one watch: a task that asks for a reading of
//! its repository and hands it to the session's status
//! (`StatusTracker::set_git`), which sends it to the clients when it changed.
//! A read never holds a turn or a client: it runs in a task of its own, each
//! git run in it is cut off at a timeout, and a read that fails leaves the
//! last state in place, marked stale.
//!
//! The read is a probe of the daemon, like the prompt's environment block, and
//! not a call of the session: it goes through the engine's `Exec` (so a
//! sandbox the host set applies) but not through the session's wrappers, which
//! a script made for the session's own commands. It starts git with the
//! daemon's environment less everything that could point it at another
//! repository or hand it config (`GIT_DIR`, `GIT_CONFIG*`, ...).
//!
//! Sessions share their readings. A [`Reads`] keeps one [`Cell`] per
//! directory it has read, keyed by the work tree's root once a read found it:
//! ten sessions in one repository read it once. A request says how new a
//! reading it needs (`need`, the time a git run must have begun after), and
//! a run that is under way, or finished, and new enough answers every session
//! that asks, so the triggers of all the sessions merge into the runs they
//! need. Every reading a cell makes goes to every session subscribed to it,
//! so a tool that finished in one session shows in the others at once. A
//! global limit ([`Timings::max_runs`]) keeps many repositories from starting
//! many gits together.
//!
//! What starts a read, in a session:
//!
//! - the session opening, and a client attaching, since the state a client
//!   sees first is the one the last read left (a reading up to a second old
//!   will do);
//! - a tool finishing (`StatusTracker::observe`) and a turn ending, since
//!   tools change files. The reading must come from a run that started after
//!   the tool finished. The wake is a stored permit, so a burst of results is
//!   one read, and the next read waits at least [`Timings::gap`];
//! - a client asking (`RefreshGitStatus`), which the terminal does when its
//!   window regains focus, the moment a `git checkout` made in another
//!   terminal is most likely to show;
//! - a slow tick while a client is attached, for a change made outside the
//!   agent. There is no file watcher: the daemon links none, a watch on
//!   `.git` would miss the commonest change (an edit of a tracked file), and
//!   a watch on the whole tree costs one inotify watch per directory. The
//!   tick fires every [`Timings::idle`], and waits [`Timings::backoff`] times
//!   as long as the last read took when that is longer, so a repository where
//!   `git status` is slow is read rarely. A reading half an interval old or
//!   less serves it. Nothing ticks for a session no interactive client is
//!   attached to.

use crate::bus::SessionBus;
use async_trait::async_trait;
use rb_tools::exec::Exec;
use rb_tools::git_status::{Reading, Root, read, root_of};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// When a watch reads again, and how much of that it may do at once.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timings {
    /// The fewest time between two reads that nothing asked for, while a
    /// client is attached.
    pub idle: Duration,
    /// The fewest time between two reads of any kind: what turns a burst of
    /// wakes into one read.
    pub gap: Duration,
    /// How many times the last read's own duration the idle wait is at
    /// least.
    pub backoff: u32,
    /// How old a reading may be for a session that opens or a client that
    /// attaches: nothing changed, the state just has to be about right.
    pub soft: Duration,
    /// The most reads, each of up to two git runs, in progress together
    /// across every repository of the daemon.
    pub max_runs: usize,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(10),
            gap: Duration::from_millis(250),
            backoff: 20,
            soft: Duration::from_secs(1),
            max_runs: 2,
        }
    }
}

/// Where a watch gets a repository's state.
#[async_trait]
pub(crate) trait GitSource: Send + Sync {
    /// The state of the repository `dir` is in.
    async fn read(&self, dir: &Path) -> Reading;

    /// The root of the work tree `dir` is in, for a session that reads from
    /// the root of its repository and must notice when its own directory has
    /// another.
    async fn root_of(&self, dir: &Path) -> Root;
}

/// Directories read through the engine's `Exec`, so a sandbox wrapper the
/// host set applies to git as it does to every other process.
pub(crate) struct ExecSource {
    pub exec: Exec,
}

#[async_trait]
impl GitSource for ExecSource {
    async fn read(&self, dir: &Path) -> Reading {
        read(&self.exec, dir).await
    }

    async fn root_of(&self, dir: &Path) -> Root {
        root_of(&self.exec, dir).await
    }
}

/// What wakes a session's watch. A wake after a change carries when it
/// happened, and the reading that answers it must come from a run that began
/// after.
#[derive(Debug, Default)]
pub(crate) struct Wake {
    notify: Notify,
    changed: Mutex<Option<Instant>>,
}

impl Wake {
    /// Something may have changed the work tree now: a tool finished, a turn
    /// ended, a client asked.
    pub fn changed(&self) {
        *self.changed.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        self.notify.notify_one();
    }

    /// A client looks at the session: the state it has should be about right.
    pub fn soft(&self) {
        self.notify.notify_one();
    }

    async fn notified(&self) {
        self.notify.notified().await;
    }

    /// When the change that woke the watch happened, if one did.
    fn take_change(&self) -> Option<Instant> {
        self.changed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }
}

/// One reading of a directory, and when the git run that made it began.
#[derive(Debug)]
pub(crate) struct Published {
    pub reading: Reading,
    /// When the run began, after it had its place among the runs allowed.
    pub started: Instant,
    pub took: Duration,
}

struct Inflight {
    /// When the run began. Empty while it waits for its place.
    started: Arc<Mutex<Option<Instant>>>,
    done: watch::Receiver<Option<Arc<Published>>>,
}

#[derive(Default)]
struct CellState {
    latest: Option<Arc<Published>>,
    inflight: Option<Inflight>,
}

/// What the daemon shares among the sessions that read one directory.
pub(crate) struct Cell {
    key: PathBuf,
    source: Arc<dyn GitSource>,
    runs: Arc<Semaphore>,
    state: Mutex<CellState>,
    /// Every reading the cell makes, for the sessions subscribed to it.
    updates: watch::Sender<Option<Arc<Published>>>,
}

impl Cell {
    fn key(&self) -> &Path {
        &self.key
    }

    fn subscribe(&self) -> watch::Receiver<Option<Arc<Published>>> {
        self.updates.subscribe()
    }

    /// A reading from a run that began after `need`: the latest, or the
    /// one under way, or a new run when neither will do. Everyone who asks
    /// while a run is under way waits for the same one.
    async fn get(self: &Arc<Self>, need: Instant) -> Arc<Published> {
        let mut done = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(latest) = &state.latest
                && latest.started > need
            {
                return latest.clone();
            }
            let joinable = state.inflight.as_ref().filter(|run| {
                run.started
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none_or(|started| started > need)
            });
            match joinable {
                Some(run) => run.done.clone(),
                None => {
                    let (tx, done) = watch::channel(None);
                    let started = Arc::new(Mutex::new(None));
                    state.inflight = Some(Inflight {
                        started: started.clone(),
                        done: done.clone(),
                    });
                    tokio::spawn(self.clone().run(started, tx));
                    done
                }
            }
        };
        loop {
            if let Some(published) = done.borrow().clone() {
                return self.newest_of(published);
            }
            if done.changed().await.is_err() {
                // The run ended with no reading: the runtime is going down.
                return Arc::new(Published {
                    reading: Reading::Unknown,
                    started: Instant::now(),
                    took: Duration::ZERO,
                });
            }
        }
    }

    /// `published`, or the cell's latest reading when a run that began after it
    /// ended first: what someone who waited for the older run is to be told is
    /// the newer.
    fn newest_of(&self, published: Arc<Published>) -> Arc<Published> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &state.latest {
            Some(latest) if latest.started > published.started => latest.clone(),
            _ => published,
        }
    }

    /// One run: wait for a place among the runs allowed, read, and tell
    /// everyone. It is a task of its own, so a session that stops waiting
    /// does not cancel what the others wait for.
    async fn run(
        self: Arc<Self>,
        began: Arc<Mutex<Option<Instant>>>,
        done: watch::Sender<Option<Arc<Published>>>,
    ) {
        let Ok(_place) = self.runs.clone().acquire_owned().await else {
            return;
        };
        let started = Instant::now();
        *began.lock().unwrap_or_else(|e| e.into_inner()) = Some(started);
        let reading = self.source.read(&self.key).await;
        let published = Arc::new(Published {
            reading,
            started,
            took: started.elapsed(),
        });
        // Two runs can be under way at once, when a change had to wait for a
        // run that began after it. The one that began later made the newer
        // reading, whichever ends first: the older one must not take its
        // place or tell anyone.
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let newest = state
                .latest
                .as_ref()
                .is_none_or(|latest| latest.started < started);
            if newest {
                state.latest = Some(published.clone());
                // Publish under the same lock so an older run cannot replace
                // a newer notification between the comparison and the send.
                self.updates.send_replace(Some(published.clone()));
            }
            if state
                .inflight
                .as_ref()
                .is_some_and(|run| Arc::ptr_eq(&run.started, &began))
            {
                state.inflight = None;
            }
        }
        done.send_replace(Some(published));
    }
}

/// Every directory the daemon reads, each shared by the sessions in it.
pub(crate) struct Reads {
    source: Arc<dyn GitSource>,
    runs: Arc<Semaphore>,
    cells: Mutex<HashMap<PathBuf, Arc<Cell>>>,
}

impl Reads {
    fn new(source: Arc<dyn GitSource>, max_runs: usize) -> Self {
        Self {
            source,
            runs: Arc::new(Semaphore::new(max_runs.max(1))),
            cells: Mutex::default(),
        }
    }

    /// The cell of `key`, made when no session has asked for it. A cell no
    /// session holds is let go.
    fn cell(&self, key: &Path) -> Arc<Cell> {
        let mut cells = self.cells.lock().unwrap_or_else(|e| e.into_inner());
        cells.retain(|_, cell| Arc::strong_count(cell) > 1);
        cells
            .entry(key.to_path_buf())
            .or_insert_with(|| {
                Arc::new(Cell {
                    key: key.to_path_buf(),
                    source: self.source.clone(),
                    runs: self.runs.clone(),
                    state: Mutex::default(),
                    updates: watch::channel(None).0,
                })
            })
            .clone()
    }
}

struct Row {
    wake: Arc<Wake>,
    stop: CancellationToken,
}

/// Every session's watch.
pub(crate) struct GitWatches {
    reads: Arc<Reads>,
    timings: Timings,
    rows: Mutex<HashMap<String, Row>>,
}

impl GitWatches {
    /// Watches that read through `exec`.
    pub fn new(exec: Exec) -> Self {
        Self::with(Arc::new(ExecSource { exec }), Timings::default())
    }

    pub fn with(source: Arc<dyn GitSource>, timings: Timings) -> Self {
        Self {
            reads: Arc::new(Reads::new(source, timings.max_runs)),
            timings,
            rows: Mutex::default(),
        }
    }

    /// Start the watch of `session_id`, whose working directory is `cwd` and
    /// whose status goes through `bus`. A session that has one already is read
    /// again instead.
    pub fn track(&self, session_id: &str, cwd: PathBuf, bus: Arc<SessionBus>) {
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(row) = rows.get(session_id) {
            row.wake.soft();
            return;
        }
        let wake = Arc::new(Wake::default());
        let stop = CancellationToken::new();
        bus.update_status({
            let wake = wake.clone();
            move |status| status.set_git_wake(wake)
        });
        tokio::spawn(watch(
            self.reads.clone(),
            cwd,
            bus,
            wake.clone(),
            stop.clone(),
            self.timings,
        ));
        rows.insert(session_id.to_string(), Row { wake, stop });
    }

    /// Read the repository of `session_id` again, soon, since something may
    /// have changed it. Nothing for a session with no watch.
    pub fn poke(&self, session_id: &str) {
        if let Some(row) = self
            .rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
        {
            row.wake.changed();
        }
    }

    /// A client looks at `session_id`: its state should be about right.
    pub fn attached(&self, session_id: &str) {
        if let Some(row) = self
            .rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
        {
            row.wake.soft();
        }
    }

    /// End the watch of `session_id`.
    pub fn stop(&self, session_id: &str) {
        if let Some(row) = self
            .rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
        {
            row.stop.cancel();
        }
    }
}

impl Drop for GitWatches {
    fn drop(&mut self) {
        for row in self
            .rows
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            row.stop.cancel();
        }
    }
}

/// `now` less `age`, or `now` when the clock has not run that long.
fn ago(age: Duration) -> Instant {
    let now = Instant::now();
    now.checked_sub(age).unwrap_or(now)
}

/// One session's watch, until `stop` fires.
async fn watch(
    reads: Arc<Reads>,
    cwd: PathBuf,
    bus: Arc<SessionBus>,
    wake: Arc<Wake>,
    stop: CancellationToken,
    timings: Timings,
) {
    // The directory's own cell, until a read says where the work tree's root
    // is: then the root's, which every session in the repository shares.
    let mut cell = reads.cell(&cwd);
    let mut updates = cell.subscribe();
    // When the run began that made the newest reading this session took: a
    // reading from an older run never replaces it.
    let mut applied: Option<Instant> = None;
    let mut need = ago(timings.soft);
    loop {
        // A session below its repository's root reads it from the root. The
        // directory may have a root of its own by now (a `git init` in it) or
        // none (the repository was removed): ask, and move when it says so.
        if cell.key() != cwd.as_path() {
            // Root lookups also start Git processes. Share the same limit
            // and release the permit before requesting the actual status.
            let root = tokio::select! {
                () = stop.cancelled() => return,
                root = async {
                    let Ok(_place) = reads.runs.acquire().await else {
                        return Root::Unknown;
                    };
                    reads.source.root_of(&cwd).await
                } => root,
            };
            let moved_to = match root {
                Root::Repo(root) if root != cell.key() => Some(root),
                Root::NotRepo => Some(cwd.clone()),
                _ => None,
            };
            if let Some(key) = moved_to {
                cell = reads.cell(&key);
                updates = cell.subscribe();
                applied = None;
            }
        }
        let published = tokio::select! {
            () = stop.cancelled() => return,
            published = cell.get(need) => published,
        };
        if let Reading::Repo(git) = &published.reading
            && Path::new(&git.root) != cell.key()
        {
            cell = reads.cell(Path::new(&git.root));
            updates = cell.subscribe();
            applied = None;
        }
        // A faster read at the root may have finished while we read the
        // subdirectory. Take that update before marking the channel seen.
        let published = updates
            .borrow_and_update()
            .clone()
            .filter(|latest| latest.started > published.started)
            .unwrap_or(published);
        take(&bus, &published, &mut applied);

        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(timings.gap) => {}
        }
        let idle = timings
            .idle
            .max(published.took.saturating_mul(timings.backoff));
        // Wait for a reason to read: a wake, or the tick of a session a
        // client looks at. A reading another session made in the meantime
        // goes to this one's clients and starts the wait over.
        need = loop {
            tokio::select! {
                () = stop.cancelled() => return,
                () = wake.notified() => {
                    break wake.take_change().unwrap_or_else(|| ago(timings.soft));
                }
                changed = updates.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let latest = updates.borrow_and_update().clone();
                    if let Some(latest) = latest {
                        take(&bus, &latest, &mut applied);
                    }
                }
                () = tokio::time::sleep(idle) => {
                    if bus.interactive_clients() > 0 {
                        break ago(idle / 2);
                    }
                }
            }
        };
    }
}

/// Give a reading to the session's status, unless it comes from a run that
/// began before the one the session's last reading came from.
fn take(bus: &SessionBus, published: &Published, applied: &mut Option<Instant>) {
    if applied.is_some_and(|began| published.started < began) {
        return;
    }
    *applied = Some(published.started);
    bus.update_status(|status| status.set_git(published.reading.clone()));
}

#[cfg(test)]
#[path = "git_watch_tests.rs"]
mod tests;
