use super::*;
use rb_ipc::stream::Event;
use rb_ipc::{ClientKind, ServerEvent, ServerMessage};
use rb_schema::status::{GitChanges, GitHead, GitStatus, StatusSnapshot};
use rb_tools::git_status::Root;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::mpsc;

fn repo(branch: &str, unstaged: u32) -> GitStatus {
    GitStatus {
        root: "/work/repo".into(),
        head: GitHead::Branch {
            name: branch.into(),
        },
        upstream: None,
        changes: GitChanges {
            unstaged,
            ..GitChanges::default()
        },
        operation: None,
        linked_worktree: false,
        stale: false,
    }
}

/// A source that answers from a script: each read takes the next answer, and
/// the last one stands from then on. A read takes `cost` of the virtual clock.
struct Scripted {
    answers: Mutex<VecDeque<Reading>>,
    last: Mutex<Option<Reading>>,
    cost: Duration,
    reads: AtomicUsize,
    dirs: Mutex<Vec<PathBuf>>,
    live: AtomicUsize,
    most_at_once: AtomicUsize,
    /// Where each directory's work tree is, when it is not the directory.
    roots: Mutex<std::collections::HashMap<PathBuf, PathBuf>>,
    root_asks: AtomicUsize,
}

impl Scripted {
    fn new(answers: impl IntoIterator<Item = Reading>) -> Arc<Self> {
        Self::slow(Duration::ZERO, answers)
    }

    fn slow(cost: Duration, answers: impl IntoIterator<Item = Reading>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into_iter().collect()),
            last: Mutex::new(None),
            cost,
            reads: AtomicUsize::new(0),
            dirs: Mutex::new(Vec::new()),
            live: AtomicUsize::new(0),
            most_at_once: AtomicUsize::new(0),
            roots: Mutex::default(),
            root_asks: AtomicUsize::new(0),
        })
    }

    /// `dir` is in the work tree at `root` from now on.
    fn root_is(&self, dir: &str, root: &str) {
        self.roots
            .lock()
            .unwrap()
            .insert(PathBuf::from(dir), PathBuf::from(root));
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn most_at_once(&self) -> usize {
        self.most_at_once.load(Ordering::SeqCst)
    }

    fn dirs(&self) -> Vec<PathBuf> {
        self.dirs.lock().unwrap().clone()
    }
}

#[async_trait]
impl GitSource for Scripted {
    async fn read(&self, dir: &Path) -> Reading {
        self.dirs.lock().unwrap().push(dir.to_path_buf());
        let now = self.live.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_at_once.fetch_max(now, Ordering::SeqCst);
        // test-lint: allow(tokio-sleep): the virtual clock of a paused runtime, the cost of a read
        tokio::time::sleep(self.cost).await;
        self.live.fetch_sub(1, Ordering::SeqCst);
        self.reads.fetch_add(1, Ordering::SeqCst);
        let mut last = self.last.lock().unwrap();
        if let Some(next) = self.answers.lock().unwrap().pop_front() {
            *last = Some(next);
        }
        last.clone().unwrap_or(Reading::Unknown)
    }

    async fn root_of(&self, dir: &Path) -> Root {
        self.root_asks.fetch_add(1, Ordering::SeqCst);
        Root::Repo(
            self.roots
                .lock()
                .unwrap()
                .get(dir)
                .cloned()
                .unwrap_or_else(|| dir.to_path_buf()),
        )
    }
}

const TIMINGS: Timings = Timings {
    idle: Duration::from_secs(10),
    gap: Duration::from_millis(250),
    backoff: 20,
    soft: Duration::from_secs(1),
    max_runs: 2,
};

/// One session: its bus, a client looking at it, and what that client was
/// sent.
struct Session {
    id: String,
    bus: Arc<SessionBus>,
    rx: mpsc::UnboundedReceiver<Arc<ServerMessage>>,
    /// The client stays attached for the length of the test.
    _client: crate::bus::AttachHandle,
}

impl Session {
    fn new(id: &str, kind: ClientKind) -> Self {
        let bus = Arc::new(SessionBus::new(id));
        bus.seed_status(StatusSnapshot {
            provider: "p".into(),
            model: "m".into(),
            mode: "regular".into(),
            ..StatusSnapshot::default()
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let client = bus.attach_as(tx, kind);
        Self {
            id: id.into(),
            bus,
            rx,
            _client: client,
        }
    }

    /// The `git` of every status the client has been sent since it last
    /// asked.
    fn statuses(&mut self) -> Vec<Option<GitStatus>> {
        let mut out = Vec::new();
        while let Ok(message) = self.rx.try_recv() {
            if let ServerMessage::Event(event) = message.as_ref()
                && let Event::Status { status } = &event.event
            {
                out.push(status.git.clone());
            }
        }
        out
    }
}

struct Harness {
    watches: GitWatches,
    /// The first session, `s1`, in `/work/repo`.
    first: Session,
}

impl Harness {
    /// A session whose status was seeded, with a client of `kind` looking at
    /// it, and watches that read `source`.
    fn new(source: &Arc<Scripted>, kind: ClientKind) -> Self {
        Self {
            watches: GitWatches::with(source.clone(), TIMINGS),
            first: Session::new("s1", kind),
        }
    }

    fn track(&self) {
        self.watches
            .track("s1", PathBuf::from("/work/repo"), self.first.bus.clone());
    }

    fn track_other(&self, session: &Session, dir: &str) {
        self.watches
            .track(&session.id, PathBuf::from(dir), session.bus.clone());
    }

    fn statuses(&mut self) -> Vec<Option<GitStatus>> {
        self.first.statuses()
    }
}

/// Let every task that can run, run, without moving the clock.
async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// Let `time` of the virtual clock go by. The test sleeps, so the runtime
/// walks through each timer on the way in order, and a wait a task sets after
/// an earlier one fired starts from where the clock then was.
async fn pass(time: Duration) {
    settle().await;
    // test-lint: allow(tokio-sleep): moves the paused runtime's clock, one timer at a time
    tokio::time::sleep(time).await;
    settle().await;
}

fn tool_result() -> ServerEvent {
    ServerEvent::ToolExecuted {
        tool: "shell".into(),
        args: serde_json::json!({}),
        result: String::new(),
    }
}

#[tokio::test(start_paused = true)]
async fn the_first_read_reaches_the_client() {
    let source = Scripted::new([Reading::Repo(repo("main", 0))]);
    let mut h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    assert_eq!(h.statuses(), [Some(repo("main", 0))]);
    assert_eq!(
        h.first.bus.status().expect("seeded").git,
        Some(repo("main", 0))
    );
}

#[tokio::test(start_paused = true)]
async fn a_burst_of_tool_results_is_one_more_read() {
    let source = Scripted::new([
        Reading::Repo(repo("main", 0)),
        Reading::Repo(repo("main", 3)),
    ]);
    let mut h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    assert_eq!(source.reads(), 1);
    h.statuses();

    for _ in 0..20 {
        h.first.bus.send(tool_result());
    }
    pass(TIMINGS.gap).await;
    assert_eq!(source.reads(), 2, "twenty results, one read");
    assert_eq!(h.statuses(), [Some(repo("main", 3))]);
    pass(TIMINGS.gap * 4).await;
    assert_eq!(source.reads(), 2, "nothing asked for another");
}

#[tokio::test(start_paused = true)]
async fn a_result_while_a_read_runs_is_read_after_it() {
    let source = Scripted::slow(
        Duration::from_secs(1),
        [
            Reading::Repo(repo("main", 0)),
            Reading::Repo(repo("main", 1)),
        ],
    );
    let h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    // The first read is under way.
    h.first.bus.send(tool_result());
    h.first.bus.send(tool_result());
    pass(Duration::from_secs(1)).await;
    pass(TIMINGS.gap).await;
    pass(Duration::from_millis(1500)).await;
    assert_eq!(source.reads(), 2);
}

#[tokio::test(start_paused = true)]
async fn the_tick_reads_for_a_client_that_looks() {
    let source = Scripted::new([
        Reading::Repo(repo("main", 0)),
        Reading::Repo(repo("topic", 0)),
    ]);
    let mut h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    h.statuses();
    pass(TIMINGS.idle - Duration::from_secs(1)).await;
    assert_eq!(source.reads(), 1, "not before the tick");
    pass(Duration::from_secs(2)).await;
    assert_eq!(source.reads(), 2);
    assert_eq!(h.statuses(), [Some(repo("topic", 0))]);
}

#[tokio::test(start_paused = true)]
async fn nothing_ticks_for_a_session_no_one_looks_at() {
    let source = Scripted::new([Reading::Repo(repo("main", 0))]);
    let h = Harness::new(&source, ClientKind::Headless);
    h.track();
    settle().await;
    pass(Duration::from_secs(600)).await;
    assert_eq!(source.reads(), 1);
    // A wake still reads: a turn ended.
    h.watches.poke("s1");
    pass(TIMINGS.gap).await;
    assert_eq!(source.reads(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_slow_read_stretches_the_wait_to_the_next() {
    let source = Scripted::slow(
        Duration::from_secs(2),
        [
            Reading::Repo(repo("main", 0)),
            Reading::Repo(repo("main", 1)),
        ],
    );
    let h = Harness::new(&source, ClientKind::Tui);
    h.track();
    pass(Duration::from_secs(2)).await;
    assert_eq!(source.reads(), 1);
    // Twenty times the 2 s the read took, from its end.
    pass(Duration::from_secs(35)).await;
    assert_eq!(source.reads(), 1, "the base tick is 10 s, the backoff 40 s");
    pass(Duration::from_secs(10)).await;
    pass(Duration::from_secs(2)).await;
    assert_eq!(source.reads(), 2);
}

#[tokio::test(start_paused = true)]
async fn what_did_not_change_is_not_sent_again() {
    let source = Scripted::new([Reading::Repo(repo("main", 1))]);
    let mut h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    assert_eq!(h.statuses().len(), 1);
    h.watches.poke("s1");
    pass(TIMINGS.gap).await;
    assert_eq!(source.reads(), 2);
    assert_eq!(h.statuses(), [], "the same state is no news");
}

#[tokio::test(start_paused = true)]
async fn a_read_with_no_answer_marks_the_state_stale_and_a_good_one_clears_it() {
    let source = Scripted::new([
        Reading::Repo(repo("main", 2)),
        Reading::Unknown,
        Reading::Repo(repo("main", 2)),
    ]);
    let mut h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    h.statuses();
    h.watches.poke("s1");
    pass(TIMINGS.gap).await;
    let stale = h.statuses();
    assert_eq!(stale.len(), 1);
    let kept = stale[0].clone().expect("the last state stays");
    assert!(kept.stale);
    assert_eq!(kept.changes.unstaged, 2);
    h.watches.poke("s1");
    pass(TIMINGS.gap).await;
    assert_eq!(h.statuses(), [Some(repo("main", 2))]);
}

#[tokio::test(start_paused = true)]
async fn a_directory_that_is_no_repository_shows_none() {
    let source = Scripted::new([Reading::Unknown, Reading::NotRepo]);
    let mut h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    // Nothing was ever read, so there is no state to mark.
    assert_eq!(h.statuses(), []);
    h.watches.poke("s1");
    pass(TIMINGS.gap).await;
    assert_eq!(h.statuses(), []);
    assert_eq!(h.first.bus.status().expect("seeded").git, None);
}

#[tokio::test(start_paused = true)]
async fn leaving_the_repository_clears_the_state() {
    let source = Scripted::new([Reading::Repo(repo("main", 0)), Reading::NotRepo]);
    let mut h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    h.statuses();
    h.watches.poke("s1");
    pass(TIMINGS.gap).await;
    assert_eq!(h.statuses(), [None]);
}

#[tokio::test(start_paused = true)]
async fn tracking_a_session_twice_starts_no_second_watch() {
    let source = Scripted::new([Reading::Repo(repo("main", 0))]);
    let h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    h.track();
    pass(TIMINGS.gap).await;
    assert_eq!(
        source.reads(),
        1,
        "the state is a moment old, and about right"
    );
    pass(TIMINGS.idle + TIMINGS.gap).await;
    assert_eq!(source.reads(), 2, "one tick, not two");
}

#[tokio::test(start_paused = true)]
async fn a_stopped_watch_reads_no_more() {
    let source = Scripted::new([Reading::Repo(repo("main", 0))]);
    let h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    h.watches.stop("s1");
    h.watches.poke("s1");
    h.first.bus.send(tool_result());
    pass(TIMINGS.idle * 3).await;
    assert_eq!(source.reads(), 1);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_watches_ends_every_watch() {
    let source = Scripted::new([Reading::Repo(repo("main", 0))]);
    let h = Harness::new(&source, ClientKind::Tui);
    h.track();
    settle().await;
    let Harness { watches, first } = h;
    drop(watches);
    first.bus.send(tool_result());
    pass(TIMINGS.idle * 3).await;
    assert_eq!(source.reads(), 1);
}

// ---- sessions that share a repository ----

#[tokio::test(start_paused = true)]
async fn sessions_opened_in_one_directory_are_read_once() {
    let source = Scripted::new([Reading::Repo(repo("main", 0))]);
    let h = Harness::new(&source, ClientKind::Tui);
    let mut second = Session::new("s2", ClientKind::Tui);
    h.track();
    h.track_other(&second, "/work/repo");
    settle().await;
    assert_eq!(source.reads(), 1, "two sessions, one run");
    assert_eq!(second.statuses(), [Some(repo("main", 0))]);
}

#[tokio::test(start_paused = true)]
async fn a_tool_in_one_session_reads_once_and_shows_in_both() {
    let source = Scripted::new([
        Reading::Repo(repo("main", 0)),
        Reading::Repo(repo("main", 4)),
    ]);
    let mut h = Harness::new(&source, ClientKind::Tui);
    let mut second = Session::new("s2", ClientKind::Tui);
    h.track();
    h.track_other(&second, "/work/repo");
    settle().await;
    h.statuses();
    second.statuses();

    h.first.bus.send(tool_result());
    pass(TIMINGS.gap).await;
    assert_eq!(source.reads(), 2, "one run for the tool");
    assert_eq!(h.statuses(), [Some(repo("main", 4))]);
    assert_eq!(
        second.statuses(),
        [Some(repo("main", 4))],
        "and the other session hears it"
    );
}

#[tokio::test(start_paused = true)]
async fn every_session_ticking_is_one_read_per_interval() {
    let source = Scripted::new([
        Reading::Repo(repo("main", 0)),
        Reading::Repo(repo("main", 1)),
    ]);
    let h = Harness::new(&source, ClientKind::Tui);
    let mut others: Vec<Session> = (2..=5)
        .map(|n| Session::new(&format!("s{n}"), ClientKind::Tui))
        .collect();
    h.track();
    for other in &others {
        h.track_other(other, "/work/repo");
    }
    settle().await;
    assert_eq!(source.reads(), 1);
    pass(TIMINGS.idle + TIMINGS.gap).await;
    assert_eq!(
        source.reads(),
        2,
        "five sessions ticked, one run answered them"
    );
    assert_eq!(
        others[3].statuses().last().cloned(),
        Some(Some(repo("main", 1)))
    );
    pass(TIMINGS.idle + TIMINGS.gap).await;
    assert_eq!(source.reads(), 3);
}

/// A session in a subdirectory finds the repository's root with its first
/// read, and reads with the sessions at the root from then on.
#[tokio::test(start_paused = true)]
async fn a_session_in_a_subdirectory_joins_the_root() {
    let source = Scripted::new([
        Reading::Repo(repo("main", 0)),
        Reading::Repo(repo("main", 0)),
        Reading::Repo(repo("main", 2)),
    ]);
    source.root_is("/work/repo/sub", "/work/repo");
    let h = Harness::new(&source, ClientKind::Tui);
    let mut deep = Session::new("s2", ClientKind::Tui);
    h.track();
    h.track_other(&deep, "/work/repo/sub");
    settle().await;
    assert_eq!(
        source.reads(),
        2,
        "each directory was read once to find the root"
    );
    let mut dirs = source.dirs();
    dirs.sort();
    assert_eq!(
        dirs,
        [PathBuf::from("/work/repo"), PathBuf::from("/work/repo/sub")]
    );
    deep.statuses();

    h.watches.poke("s2");
    pass(TIMINGS.gap).await;
    assert_eq!(source.reads(), 3, "one run for both sessions");
    assert_eq!(source.dirs().last(), Some(&PathBuf::from("/work/repo")));
    assert_eq!(deep.statuses(), [Some(repo("main", 2))]);
}

#[tokio::test(start_paused = true)]
async fn a_change_after_a_run_began_is_not_answered_by_it() {
    let source = Scripted::slow(
        Duration::from_secs(1),
        [
            Reading::Repo(repo("main", 0)),
            Reading::Repo(repo("main", 1)),
        ],
    );
    let h = Harness::new(&source, ClientKind::Tui);
    let second = Session::new("s2", ClientKind::Tui);
    h.track();
    settle().await;
    // The first run is half done when the other session's tool finishes.
    pass(Duration::from_millis(500)).await;
    h.track_other(&second, "/work/repo");
    second.bus.send(tool_result());
    pass(Duration::from_secs(5)).await;
    assert_eq!(
        source.reads(),
        2,
        "the change needs a run that began after it"
    );
}

#[tokio::test(start_paused = true)]
async fn many_repositories_are_read_a_few_at_a_time() {
    let source = Scripted::slow(Duration::from_secs(1), [Reading::NotRepo]);
    let h = Harness::new(&source, ClientKind::Tui);
    let sessions: Vec<Session> = (0..9)
        .map(|n| Session::new(&format!("r{n}"), ClientKind::Tui))
        .collect();
    for (n, session) in sessions.iter().enumerate() {
        h.track_other(session, &format!("/work/repo{n}"));
    }
    settle().await;
    pass(Duration::from_secs(10)).await;
    assert_eq!(source.reads(), 9, "every repository was read");
    assert_eq!(
        source.most_at_once(),
        TIMINGS.max_runs,
        "two at a time, no more"
    );
}

/// A `git init` in the directory a session works in, below the root it was
/// reading, shows at the next refresh.
#[tokio::test(start_paused = true)]
async fn a_repository_made_below_the_root_is_noticed() {
    let inner = GitStatus {
        root: "/work/repo/sub".into(),
        ..repo("inner", 1)
    };
    let source = Scripted::new([
        Reading::Repo(repo("main", 0)),
        Reading::Repo(repo("main", 0)),
        Reading::Repo(inner.clone()),
        Reading::Repo(repo("main", 0)),
    ]);
    source.root_is("/work/repo/sub", "/work/repo");
    let h = Harness::new(&source, ClientKind::Tui);
    let mut deep = Session::new("s2", ClientKind::Tui);
    h.track();
    h.track_other(&deep, "/work/repo/sub");
    settle().await;
    deep.statuses();

    // `git init` in the subdirectory: it is its own work tree now.
    source.root_is("/work/repo/sub", "/work/repo/sub");
    h.watches.poke("s2");
    pass(TIMINGS.gap).await;
    assert_eq!(deep.statuses(), [Some(inner)]);
    assert_eq!(
        source.dirs().last(),
        Some(&PathBuf::from("/work/repo/sub")),
        "the new repository is read where it is"
    );

    // And back: the subdirectory's repository is removed, and a read of the
    // directory finds the root above it again.
    h.watches.poke("s2");
    pass(TIMINGS.gap).await;
    assert_eq!(deep.statuses(), [Some(repo("main", 0))]);
}

/// A source that holds every read until the test lets it go, with the
/// reading it then returns.
struct Gated {
    gates: Mutex<VecDeque<tokio::sync::oneshot::Receiver<Reading>>>,
}

#[async_trait]
impl GitSource for Gated {
    async fn read(&self, _dir: &Path) -> Reading {
        let gate = self
            .gates
            .lock()
            .unwrap()
            .pop_front()
            .expect("a gate for it");
        gate.await.expect("let go")
    }

    async fn root_of(&self, dir: &Path) -> Root {
        Root::Repo(dir.to_path_buf())
    }
}

/// A change that cannot join the run under way starts one more. The newer
/// run may end first, and the older one must neither take its place nor tell
/// anyone what it saw.
#[tokio::test(start_paused = true)]
async fn an_older_run_that_ends_last_changes_nothing() {
    let (first_tx, first_rx) = tokio::sync::oneshot::channel();
    let (old_tx, old_rx) = tokio::sync::oneshot::channel();
    let (new_tx, new_rx) = tokio::sync::oneshot::channel();
    let source = Arc::new(Gated {
        gates: Mutex::new(VecDeque::from([first_rx, old_rx, new_rx])),
    });
    let watches = GitWatches::with(source, TIMINGS);
    let mut first = Session::new("s1", ClientKind::Tui);
    let mut second = Session::new("s2", ClientKind::Tui);
    watches.track("s1", PathBuf::from("/work/repo"), first.bus.clone());
    watches.track("s2", PathBuf::from("/work/repo"), second.bus.clone());
    settle().await;
    first_tx.send(Reading::Repo(repo("start", 0))).unwrap();
    pass(TIMINGS.gap * 2).await;

    // A tool finishes in one session and a run starts for it. Later one
    // finishes in the other: that change cannot join the run under way, which
    // began before it, so a second run starts beside the first.
    first.bus.send(tool_result());
    pass(TIMINGS.gap * 2).await;
    second.bus.send(tool_result());
    pass(TIMINGS.gap * 2).await;
    first.statuses();
    second.statuses();

    // The newer one ends first, then the older.
    new_tx.send(Reading::Repo(repo("new", 2))).unwrap();
    pass(TIMINGS.gap).await;
    old_tx.send(Reading::Repo(repo("old", 1))).unwrap();
    pass(TIMINGS.gap).await;

    for session in [&mut first, &mut second] {
        let seen = session.statuses();
        assert!(
            !seen.contains(&Some(repo("old", 1))),
            "{}: the older reading came after the newer: {seen:?}",
            session.id
        );
        let held = session.bus.status().expect("seeded").git;
        assert_eq!(held, Some(repo("new", 2)), "{}", session.id);
    }
}

/// A slow first read in a subdirectory can finish after a newer reading at
/// the root. The session needs that reading even if no further event arrives.
#[tokio::test(start_paused = true)]
async fn joining_the_root_takes_its_newer_reading() {
    let (sub_tx, sub_rx) = tokio::sync::oneshot::channel();
    let (root_tx, root_rx) = tokio::sync::oneshot::channel();
    let source = Arc::new(Gated {
        gates: Mutex::new(VecDeque::from([sub_rx, root_rx])),
    });
    let watches = GitWatches::with(source, TIMINGS);
    let deep = Session::new("deep", ClientKind::Tui);
    let root = Session::new("root", ClientKind::Tui);
    watches.track("deep", PathBuf::from("/work/repo/sub"), deep.bus.clone());
    settle().await;
    pass(TIMINGS.gap).await;
    watches.track("root", PathBuf::from("/work/repo"), root.bus.clone());
    settle().await;
    root_tx.send(Reading::Repo(repo("new", 1))).unwrap();
    settle().await;
    sub_tx.send(Reading::Repo(repo("old", 0))).unwrap();
    settle().await;
    assert_eq!(deep.bus.status().unwrap().git, Some(repo("new", 1)));
}
