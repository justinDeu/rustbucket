//! The sweep of the test temp parents: `rb-t<pid>` per test process and
//! `rb-r<pid>` per build run.
//!
//! Tests make their temp directories under a per-process parent in the test
//! base, so a process that dies without dropping them (a timeout kill, an
//! interrupt, the OOM killer) leaves one parent behind instead of one
//! directory per test, and the first parent the next process makes sweeps
//! what dead processes left ([`sweep_around`]).
//!
//! "Dead" cannot mean "`/proc/<pid>` is missing": that asks the sweeper's
//! own PID namespace, and a live process in another one (a container, CI,
//! `bwrap --unshare-pid`) that shares the base looks dead and would lose its
//! directories mid-test. Every parent carries an owner marker
//! ([`MARKER_NAME`]) instead: the pid that made it and the start time
//! `/proc/<pid>/stat` reports (field 22), which survives the kernel's reuse
//! of the id. A parent is removed only when both hold:
//!
//! - the marker names a process that is gone, or whose id another process
//!   reused (a different start time). A marker that is missing, unreadable
//!   or names no id proves nothing either way: the parent counts as
//!   unnamed;
//! - the parent's mtime is older than [`SWEEP_GRACE`] (six hours), so
//!   whatever the marker says, nothing a process touched recently is ever
//!   removed. This is all the safety an unnamed parent gets: gone after the
//!   grace period, never within it.
//!
//! Only a name of exactly one of the prefixes and the canonical decimal of a
//! nonzero id is considered ([`parent_pid`]): `rb-t0` and `rb-t007` name no
//! process, and neither does anything else in the base, whatever made it.
//!
//! Taking an empty parent unlinks its marker before the `remove_dir` that a
//! directory made just then can fail, and making one writes the marker just
//! after the directory: two windows, microseconds wide, in which the parent
//! stands without its marker. Every change this process makes to its own
//! parent, and every check of its marker ([`owner_marker_present`]), holds
//! one lock ([`PARENT_LOCK`]), so a thread of this process never observes
//! the parent half-done. A process outside cannot take that lock and does
//! not need to: the grace period above, which stands before the marker
//! question, spans the windows many times over.
//!
//! [`rb_testing::TestDir`] (a dev-only crate), the always-compiled
//! `rb_script::testing` and `rustbucket plugin test` share this crate, and
//! `scripts/cargo` mirrors the sweep in shell for the run parents it makes:
//! keep the two in step. The crate is std only, so the dev-only and the
//! always-compiled callers share it without an edge the layers forbid.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// The name of a per-process test parent: `rb-t` and the process id, in the
/// test base. Short, because Unix socket paths under it must stay within
/// 107 bytes.
pub const PARENT_PREFIX: &str = "rb-t";

/// The name of a run parent: `rb-r` and the process id of the build script
/// that pointed `TMPDIR` at it (`scripts/cargo`), so the plain `tempfile`
/// directories test code makes land under it. Short for the same reason as
/// [`PARENT_PREFIX`]: test parents nest inside it.
pub const RUN_PARENT_PREFIX: &str = "rb-r";

/// How long a parent must have sat untouched before the sweep may remove
/// it, whatever its marker says: the safety of a process the sweeper cannot
/// see (it lives in another PID namespace) and of a parent with no marker.
/// A killed run's leftovers linger up to this long; the base is a directory
/// on disk, so that is cheap.
pub const SWEEP_GRACE: Duration = Duration::from_secs(6 * 60 * 60);

/// The owner marker inside a parent: `<pid> <start time>` on one line, the
/// start time `/proc/<pid>/stat` reports in field 22 (and no start time off
/// Linux, which has no `/proc` to ask). `scripts/cargo` writes the same
/// file, with the same layout, for the run parents it makes.
pub const MARKER_NAME: &str = ".rb-owner";

/// Whether `RB_KEEP_TEST_DIRS=1` asks for test directories to outlive their
/// tests: kept on drop with the path printed, and the callers stand the
/// sweep down, so what a run left behind stays inspectable.
pub fn keep_requested() -> bool {
    std::env::var_os("RB_KEEP_TEST_DIRS").is_some_and(|v| v == "1")
}

/// The process id `name` stands for, when `name` is exactly a test parent
/// ([`PARENT_PREFIX`]) or a run parent ([`RUN_PARENT_PREFIX`]) followed by
/// the id in its canonical decimal form: digits only, no leading zeros,
/// nonzero (`rb-t0` and `rb-t007` name no process), nothing after. Anything
/// else is not ours, and the sweep never touches it.
pub fn parent_pid(name: &OsStr) -> Option<u32> {
    let name = name.to_str()?;
    let id = [PARENT_PREFIX, RUN_PARENT_PREFIX]
        .into_iter()
        .find_map(|prefix| name.strip_prefix(prefix))?;
    canonical_id(id)
}

/// The id `text` stands for, when it is its own canonical decimal form:
/// digits only, no leading zeros, nonzero, nothing after.
fn canonical_id(text: &str) -> Option<u32> {
    let pid: u32 = text.parse().ok()?;
    (pid != 0 && pid.to_string() == text).then_some(pid)
}

/// Sweep what dead processes left around `base`: the per-process test
/// parents ([`PARENT_PREFIX`]) in it and, when `base` is itself a run parent
/// ([`RUN_PARENT_PREFIX`], which a build recipe points `TMPDIR` at), the run
/// parents of killed runs beside it. The base this process stands in is left
/// alone whatever its id, so a run whose build script died while its tests
/// still run keeps its ground; a later run sweeps it. Nothing younger than
/// [`SWEEP_GRACE`] and nothing whose marker names a live process is removed
/// ([`stale`]). The callers stand the sweep down for `RB_KEEP_TEST_DIRS=1`
/// ([`keep_requested`]).
pub fn sweep_around(base: &Path) {
    sweep(base, None);
    if is_run_parent(base)
        && let Some(outer) = base.parent()
    {
        sweep(outer, Some(base));
    }
}

/// Remove the stale parents in `dir`, each with everything in it. `keep`
/// names one entry to leave alone whatever it holds; only a name of exactly
/// one of the prefixes and a canonical process id is considered
/// ([`stale`]), so anything else in `dir`, whatever made it, stays.
fn sweep(dir: &Path, keep: Option<&Path>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if keep == Some(path.as_path()) {
            continue;
        }
        if stale(&entry.file_name(), &path)
            && let Err(err) = std::fs::remove_dir_all(&path)
        {
            eprintln!(
                "rb-sweep: cannot remove {} of a finished process: {err}",
                path.display()
            );
        }
    }
}

/// Whether `path`, named `name`, is a stale parent the sweep may remove:
/// a name of exactly one of the prefixes and the canonical decimal of a
/// nonzero id, the grace period past, and no marker naming a live owner.
fn stale(name: &OsStr, path: &Path) -> bool {
    parent_pid(name).is_some()
        // The grace period first: nothing a process touched recently is ever
        // removed, whatever the marker says, so a process the sweeper cannot
        // see is safe while it works.
        && older_than_grace(path)
        // Then the owner: gone, or its id reused by another process. A
        // parent with no marker that parses is unnamed, and the grace
        // period above was all the safety it had.
        && !owner(path).is_some_and(|owner| owner_alive(&owner))
}

/// Whether `path`'s mtime is older than [`SWEEP_GRACE`]. An mtime that
/// cannot be read, or lies in the future (a clock that moved), counts as
/// young: the sweep never removes what it cannot date.
fn older_than_grace(path: &Path) -> bool {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= SWEEP_GRACE)
}

/// Whether `path` is a run parent by name: exactly [`RUN_PARENT_PREFIX`]
/// and a canonical process id ([`canonical_id`]).
fn is_run_parent(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix(RUN_PARENT_PREFIX))
        .is_some_and(|id| canonical_id(id).is_some())
}

/// The process a parent's marker names.
struct Owner {
    pid: u32,
    start: Option<u64>,
}

/// The owner a parent's marker names, when the file is there and its first
/// word is a process id. Anything else (missing, unreadable, no id in it)
/// is `None`: an unnamed parent. The start time is `None` when the marker
/// carries none that parses: off Linux, or a short write.
fn owner(parent: &Path) -> Option<Owner> {
    let text = std::fs::read_to_string(parent.join(MARKER_NAME)).ok()?;
    let pid = text.split_whitespace().next()?.parse().ok()?;
    let start = text
        .split_whitespace()
        .nth(1)
        .and_then(|field| field.parse().ok());
    Some(Owner { pid, start })
}

/// Whether the process the marker names still runs with the start time it
/// had when the parent was made. A pid that runs but carries no start time
/// to compare (off Linux, or a short write) counts as alive: nothing proves
/// the id was reused.
fn owner_alive(owner: &Owner) -> bool {
    pid_is_running(owner.pid)
        && match (owner.start, process_start(owner.pid)) {
            (None, _) | (_, None) => true,
            (Some(marked), Some(now)) => marked == now,
        }
}

/// Serializes this process's changes to its own parent — making it
/// ([`ensure_parent`], [`make_process_parent`]), taking it
/// ([`remove_parent_if_empty`]) — with every check of its marker
/// ([`owner_marker_present`]). The take of an empty parent unlinks the
/// marker before the `remove_dir` that a directory made just then can fail,
/// and the write-back closes that window only microseconds later; the lock
/// keeps a thread of this process from landing inside it. A process outside
/// (the sweep of another test binary) cannot take the lock and never needs
/// to: [`SWEEP_GRACE`], which the sweep asks before the marker, spans the
/// window many times over.
static PARENT_LOCK: Mutex<()> = Mutex::new(());

/// [`PARENT_LOCK`], held. A panic in a critical section — none is expected,
/// the filesystem errors are handled — would poison the lock; the parent on
/// disk is still consistent, so the poison is ignored.
fn parent_lock() -> MutexGuard<'static, ()> {
    PARENT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Write the owner marker of this process into `parent`, best effort: a
/// parent without one is still safe within the grace period. The marker is
/// written when the parent is made ([`ensure_parent`]) and back when a
/// directory made just then stops the parent's removal
/// ([`remove_parent_if_empty`]). The caller holds [`PARENT_LOCK`].
fn write_owner_marker(parent: &Path) {
    let mut text = std::process::id().to_string();
    if let Some(start) = process_start(std::process::id()) {
        text.push(' ');
        text.push_str(&start.to_string());
    }
    text.push('\n');
    if let Err(err) = std::fs::write(parent.join(MARKER_NAME), text) {
        eprintln!(
            "rb-sweep: cannot write the owner marker of {}: {err}",
            parent.display()
        );
    }
}

/// Create `parent` when it is missing and write its owner marker, as one
/// step under [`PARENT_LOCK`]: the body of [`make_process_parent`] and the
/// recovery of a maker that found the parent taken a moment ago, which
/// remakes it marker included.
pub fn ensure_parent(parent: &Path) -> std::io::Result<()> {
    let _guard = parent_lock();
    make_parent_locked(parent)
}

/// Create one child of a process parent. On the fast path the child
/// itself keeps the parent alive. If a concurrent drop took the parent,
/// hold the cleanup lock until both the marker and the new child exist.
/// The closure only creates the child and must not reenter the lock.
pub fn create_child<T>(
    parent: &Path,
    mut make: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    match make() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _guard = parent_lock();
            make_parent_locked(parent)?;
            make()
        }
        result => result,
    }
}

fn make_parent_locked(parent: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(parent)
        .map_err(|err| std::io::Error::other(format!("cannot make {}: {err}", parent.display())))?;
    write_owner_marker(parent);
    Ok(())
}

/// This process's test parent in `base`, made with its owner marker:
/// [`PARENT_PREFIX`] and the process id, under which every test directory
/// the process makes sits.
pub fn make_process_parent(base: &Path) -> std::io::Result<PathBuf> {
    let parent = base.join(format!("{PARENT_PREFIX}{}", std::process::id()));
    ensure_parent(&parent)?;
    Ok(parent)
}

/// Whether `parent` carries its owner marker ([`MARKER_NAME`]), asked under
/// [`PARENT_LOCK`]: a check made this way never lands in the take's short
/// window without the marker, however hard the drops of this process race
/// it. `false` also when the parent does not stand at all. An observer that
/// cannot take the lock — the sweep of another process — reads the marker
/// only past [`SWEEP_GRACE`], which spans that window many times over.
pub fn owner_marker_present(parent: &Path) -> bool {
    let _guard = parent_lock();
    parent.join(MARKER_NAME).is_file()
}

/// Take `parent` with the last directory in it: drop-time cleanup. A
/// neighbour — a directory this process still holds — keeps the parent and
/// its marker untouched, so the common drop opens no window at all. When
/// the parent holds nothing but the marker, the marker goes first (the
/// `remove_dir` refuses a non-empty directory) and, should a directory made
/// just then stop the removal after all, it is written back: while the
/// process lives, the sweep must find it. All under [`PARENT_LOCK`], so a
/// check through [`owner_marker_present`] never sees the take half-done. A
/// concurrent drop that took the parent first leaves nothing to write back
/// to.
pub fn remove_parent_if_empty(parent: &Path) {
    let _guard = parent_lock();
    // A neighbour keeps the parent: the marker stays where it is. This is
    // the common drop, in which no window opens at all.
    if let Ok(entries) = std::fs::read_dir(parent)
        && entries
            .flatten()
            .any(|entry| entry.file_name().as_os_str() != OsStr::new(MARKER_NAME))
    {
        return;
    }
    let _ = std::fs::remove_file(parent.join(MARKER_NAME));
    if std::fs::remove_dir(parent).is_err() && parent.is_dir() {
        write_owner_marker(parent);
    }
}

/// Set `path`'s mtime that far back, so a test can pretend the grace period
/// has passed without waiting for it. A file or a directory, one the caller
/// owns.
pub fn set_modified_age(path: &Path, age: Duration) -> std::io::Result<()> {
    let file = std::fs::File::open(path)?;
    let when = std::time::SystemTime::now()
        .checked_sub(age)
        .expect("a time before now");
    file.set_times(std::fs::FileTimes::new().set_modified(when))
}

#[cfg(target_os = "linux")]
/// Whether a process with `pid` runs. A zombie holds its `/proc` entry
/// until it is reaped, so a zombie's parent is kept this once and swept by
/// a later run.
fn pid_is_running(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(not(target_os = "linux"))]
/// With no `/proc` to ask (off Linux) no process counts as dead, so the
/// sweep removes nothing.
fn pid_is_running(_pid: u32) -> bool {
    true
}

#[cfg(target_os = "linux")]
/// The start time `/proc/<pid>/stat` reports, field 22: the process's
/// identity beyond its id, which the kernel reuses. `comm` (field 2) can
/// hold parens and spaces, so the fields are counted after the last closing
/// paren of it, where field 3 is the first.
fn process_start(pid: u32) -> Option<u64> {
    let stat =
        std::fs::read_to_string(Path::new("/proc").join(pid.to_string()).join("stat")).ok()?;
    let after_comm = &stat[stat.rfind(')')? + 1..];
    after_comm
        .split_whitespace()
        .nth(22 - 3)
        .and_then(|field| field.parse().ok())
}

#[cfg(not(target_os = "linux"))]
/// No `/proc` to read off Linux, so a marker names only the pid.
fn process_start(_pid: u32) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAST_GRACE: Duration = Duration::from_secs(6 * 60 * 60 + 60);
    const WITHIN_GRACE: Duration = Duration::from_secs(60);

    /// A parent of `pid` in `base`, with `marker` for its owner marker
    /// (`None`: none) and its mtime set `age` back.
    fn parent(base: &Path, pid: u32, marker: Option<&str>, age: Duration) -> PathBuf {
        let dir = base.join(format!("{PARENT_PREFIX}{pid}"));
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(marker) = marker {
            std::fs::write(dir.join(MARKER_NAME), marker).unwrap();
        }
        set_modified_age(&dir, age).unwrap();
        dir
    }

    #[test]
    fn only_a_canonical_decimal_id_names_a_process() {
        let pid = |name: &str| parent_pid(OsStr::new(name));
        assert_eq!(pid("rb-t123"), Some(123));
        assert_eq!(pid("rb-r7"), Some(7));
        assert_eq!(pid("rb-t4294967295"), Some(u32::MAX));
        // Leading zeros, zero, an id no process can have, and near misses.
        for name in [
            "rb-t0",
            "rb-t007",
            "rb-r00",
            "rb-t4294967296",
            "rb-t",
            "rb-trox",
            "rb-t1x2",
            "rb-t-1",
            "rb-t 1",
            "someone-elses-dir",
        ] {
            assert_eq!(pid(name), None, "{name} names no process");
        }
    }

    /// This process's own start time, for markers that must name it.
    fn this_start() -> u64 {
        process_start(std::process::id()).expect("this process's start time")
    }

    #[test]
    fn the_marker_names_this_process_and_it_counts_as_alive() {
        let base = tempfile::tempdir().unwrap();
        let parent = make_process_parent(base.path()).unwrap();
        let owner = owner(&parent).expect("the marker names an owner");
        assert_eq!(owner.pid, std::process::id());
        assert_eq!(owner.start, Some(this_start()));
        assert!(owner_alive(&owner));
        // The marker names the process that made the parent, the layout
        // `scripts/cargo` writes too.
        let text = std::fs::read_to_string(parent.join(MARKER_NAME)).unwrap();
        assert_eq!(text, format!("{} {}\n", std::process::id(), this_start()));
    }

    /// The heart of the liveness check: a parent whose owner runs with the
    /// start time it had is kept, however long it has sat untouched.
    #[test]
    fn a_live_owner_keeps_its_parent_past_the_grace_period() {
        let base = tempfile::tempdir().unwrap();
        let ours = format!("{} {}\n", std::process::id(), this_start());
        let live = parent(base.path(), std::process::id(), Some(&ours), PAST_GRACE);

        sweep_around(base.path());

        assert!(live.is_dir(), "a live process's parent was swept");
    }

    /// A process the sweeper cannot see: its pid runs in the sweeper's own
    /// namespace, held by another process, so the marker's start time
    /// differs. Kept within the grace period, swept after it.
    #[test]
    fn a_foreign_namespace_owner_is_kept_within_the_grace_and_swept_after() {
        let base = tempfile::tempdir().unwrap();
        let foreign = format!("{} {}\n", std::process::id(), this_start() + 1);
        let live = parent(
            base.path(),
            std::process::id(),
            Some(&foreign),
            WITHIN_GRACE,
        );

        sweep_around(base.path());
        assert!(live.is_dir(), "a foreign process's fresh parent was swept");

        set_modified_age(&live, PAST_GRACE).unwrap();
        sweep_around(base.path());
        assert!(
            !live.exists(),
            "a foreign process's parent outlived the grace period"
        );
    }

    /// The start time is what tells a reused id from the owner: the same
    /// pid with the same start time is the owner back (see
    /// [`a_live_owner_keeps_its_parent_past_the_grace_period`]), and a
    /// marker that carries none counts the pid as alive while it runs.
    #[test]
    fn a_marker_without_a_start_time_keeps_a_running_pid() {
        let base = tempfile::tempdir().unwrap();
        let short = format!("{}\n", std::process::id());
        let kept = parent(base.path(), std::process::id(), Some(&short), PAST_GRACE);

        sweep_around(base.path());

        assert!(kept.is_dir(), "a running pid with no start time was swept");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_dead_owner_is_kept_within_the_grace_and_swept_after() {
        let base = tempfile::tempdir().unwrap();
        // A child that has been waited for is reaped, so no `/proc` entry
        // of it remains: a process that died and left its parent behind.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let stale = parent(
            base.path(),
            dead,
            Some(&format!("{dead} 1\n")),
            WITHIN_GRACE,
        );

        sweep_around(base.path());
        assert!(stale.is_dir(), "a dead process's fresh parent was swept");

        set_modified_age(&stale, PAST_GRACE).unwrap();
        sweep_around(base.path());
        assert!(!stale.exists(), "a dead process's parent was kept");
    }

    /// A parent from before markers: the grace period is all the safety it
    /// gets, and all it needs.
    #[test]
    #[cfg(target_os = "linux")]
    fn an_unnamed_parent_is_kept_within_the_grace_and_swept_after() {
        let base = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let unnamed = parent(base.path(), dead, None, WITHIN_GRACE);

        sweep_around(base.path());
        assert!(unnamed.is_dir(), "a fresh unnamed parent was swept");

        set_modified_age(&unnamed, PAST_GRACE).unwrap();
        sweep_around(base.path());
        assert!(
            !unnamed.exists(),
            "an unnamed parent was kept past the grace"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn names_that_are_not_ours_are_never_swept() {
        let base = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let others = [
            format!("{PARENT_PREFIX}007"),
            format!("{PARENT_PREFIX}0"),
            format!("{RUN_PARENT_PREFIX}00{dead}"),
            format!("{PARENT_PREFIX}rox"),
            format!("{PARENT_PREFIX}1x2"),
            PARENT_PREFIX.to_string(),
            format!("{PARENT_PREFIX}99999999999"),
            "someone-elses-dir".to_string(),
        ];
        for other in &others {
            let path = base.path().join(other);
            std::fs::create_dir_all(&path).unwrap();
            set_modified_age(&path, PAST_GRACE).unwrap();
        }

        sweep_around(base.path());

        for other in &others {
            assert!(
                base.path().join(other).is_dir(),
                "{other} was swept, and only canonical rb-t< pid > and rb-r< pid > names are ours"
            );
        }
    }

    /// A mtime in the future (a clock that moved) cannot be dated, so the
    /// parent counts as young.
    #[test]
    fn an_undatable_parent_is_kept() {
        let base = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let future = parent(
            base.path(),
            dead,
            Some(&format!("{dead} 1\n")),
            WITHIN_GRACE,
        );
        let file = std::fs::File::open(&future).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + Duration::from_secs(3600)),
        )
        .unwrap();

        sweep_around(base.path());

        assert!(future.is_dir(), "an undatable parent was swept");
    }

    /// A run parent as the base: the sweep takes the stale run parents
    /// beside it, and never the base this process stands in, even when the
    /// id in its own name belongs to a process that no longer runs.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_sweep_around_a_run_parent_takes_neighbours_not_the_base() {
        let outer = tempfile::tempdir().unwrap();
        let mut first = std::process::Command::new("true").spawn().unwrap();
        let mut second = std::process::Command::new("true").spawn().unwrap();
        let (dead_base, dead_run) = (first.id(), second.id());
        first.wait().unwrap();
        second.wait().unwrap();
        // This process's base is a run parent whose owner is gone, as it is
        // when the build script of a live test run was killed on the way.
        let base = outer.path().join(format!("{RUN_PARENT_PREFIX}{dead_base}"));
        let stale = parent(
            outer.path(),
            dead_run,
            Some(&format!("{dead_run} 1\n")),
            PAST_GRACE,
        );
        std::fs::create_dir_all(base.join("rb-t1")).unwrap();

        sweep_around(&base);

        assert!(
            base.join("rb-t1").is_dir(),
            "the base went with a neighbour"
        );
        assert!(!stale.exists(), "a dead run's parent was kept");
    }

    #[test]
    fn recreating_a_parent_protects_the_first_child_until_it_exists() {
        let base = tempfile::tempdir().unwrap();
        let parent = make_process_parent(base.path()).unwrap();
        remove_parent_if_empty(&parent);
        let child = parent.join("new");
        let mut tries = 0;
        create_child(&parent, || {
            tries += 1;
            if tries == 2 {
                assert!(parent.join(MARKER_NAME).is_file());
                assert!(matches!(
                    PARENT_LOCK.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
            }
            std::fs::create_dir(&child)
        })
        .unwrap();
        assert_eq!(tries, 2);
        remove_parent_if_empty(&parent);
        assert!(child.is_dir() && owner_marker_present(&parent));
        let error = create_child(&parent, || std::fs::create_dir(&child)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn a_neighbour_keeps_the_parent_and_its_marker_until_it_goes() {
        let base = tempfile::tempdir().unwrap();
        let parent = make_process_parent(base.path()).unwrap();

        // A neighbour: the drop leaves the parent and its marker untouched,
        // so the common drop opens no window at all.
        std::fs::create_dir(parent.join("neighbour")).unwrap();
        remove_parent_if_empty(&parent);
        assert!(parent.is_dir(), "a live neighbour did not stop the removal");
        assert!(
            owner(&parent).is_some_and(|owner| owner_alive(&owner)),
            "the marker did not survive the drop of a neighbour"
        );

        std::fs::remove_dir(parent.join("neighbour")).unwrap();
        remove_parent_if_empty(&parent);
        assert!(!parent.exists(), "an empty parent outlived its directories");
    }

    /// The take of an empty parent unlinks its marker before the
    /// `remove_dir` that a directory made just then can fail, and the
    /// write-back closes that window only microseconds later
    /// ([`remove_parent_if_empty`]). `rb_script::testing`'s wiring test —
    /// "the parent carries the owner marker the sweep reads" — hit the
    /// window once, under load, in another thread of its own process: a
    /// `TestDir` dropped, the anchor directories around it stopped the
    /// removal, and the check ran between the unlink and the write-back.
    /// Every drop now leaves the marker untouched while a neighbour lives
    /// and holds [`PARENT_LOCK`] when it takes, and every marker check of
    /// this process holds the same lock; against the code before that,
    /// this race failed in seconds.
    #[test]
    fn a_marker_check_racing_drops_never_sees_the_parent_without_it() {
        let base = tempfile::tempdir().unwrap();
        let parent = make_process_parent(base.path()).unwrap();
        // The anchor: a directory that lives for the whole race, as the
        // scratch root of `rb_script::testing` lives while `TestDir`s drop
        // around it. Every drop of the race runs its take against a parent
        // the anchor keeps non-empty.
        let anchor = parent.join("anchor");
        std::fs::create_dir(&anchor).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);

        let checks = std::thread::scope(|scope| {
            let parent = &parent;
            let done = &done;
            // The dropper: two thousand drops of a directory the anchor
            // outlives, each one running the take the anchor stops.
            let dropper = scope.spawn(move || {
                for _ in 0..2_000 {
                    remove_parent_if_empty(parent);
                }
                done.store(true, std::sync::atomic::Ordering::Release);
            });
            // The checker: the marker question of the wiring test, asked
            // against the drops, always in one piece with them.
            let checker = scope.spawn(move || {
                let mut checks = 0u32;
                while !done.load(std::sync::atomic::Ordering::Acquire) && checks < 100_000 {
                    checks += 1;
                    let _guard = parent_lock();
                    assert!(
                        !parent.is_dir() || parent.join(MARKER_NAME).is_file(),
                        "the live parent stood without its owner marker"
                    );
                }
                checks
            });
            let checks = checker.join().expect("the checker");
            dropper.join().expect("the dropper");
            checks
        });

        assert!(checks > 0, "the checker never ran against the drops");
        // The anchor gone, the last take empties the parent: the take
        // itself ran too.
        std::fs::remove_dir(&anchor).unwrap();
        remove_parent_if_empty(&parent);
        assert!(!parent.exists(), "an empty parent outlived its anchor");
    }

    /// The sweep another test process would run, against the base while
    /// this process's parent is made, used and taken: the live parent and
    /// its marker always survive it — the grace period stands before the
    /// marker question, so even a parent mid-take, marker unlinked, is too
    /// young to touch — and the genuinely dead parent beside it still goes.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_sweep_racing_the_parent_churn_takes_only_the_dead() {
        let base = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let stale = parent(base.path(), dead, Some(&format!("{dead} 1\n")), PAST_GRACE);

        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let base = base.path();
            let done = &done;
            // The sweeper: what the first parent of another test process
            // runs against the base, again and again while this one churns.
            // Bounded, so a churn that fails cannot leave it sweeping
            // forever.
            scope.spawn(move || {
                let mut sweeps = 0u32;
                while !done.load(std::sync::atomic::Ordering::Acquire) && sweeps < 200_000 {
                    sweeps += 1;
                    sweep_around(base);
                }
            });
            // The churn: the parent is made with its marker, used, and
            // taken by its last directory's drop, two thousand times, each
            // step checked the way the sweep's own rules decide it.
            scope.spawn(move || {
                for _ in 0..2_000 {
                    let parent = make_process_parent(base).unwrap();
                    assert!(
                        owner_marker_present(&parent),
                        "the made parent stood without its marker"
                    );
                    let neighbour = parent.join("neighbour");
                    std::fs::create_dir(&neighbour).unwrap();
                    assert!(
                        parent.is_dir() && owner_marker_present(&parent),
                        "the live parent did not survive the sweep"
                    );
                    std::fs::remove_dir(&neighbour).unwrap();
                    remove_parent_if_empty(&parent);
                    assert!(!parent.exists(), "the empty parent was not taken");
                }
                done.store(true, std::sync::atomic::Ordering::Release);
            });
        });

        // Once more with the churn over, so the dead parent is judged
        // whatever the racing sweeper managed.
        sweep_around(base.path());
        assert!(!stale.exists(), "the dead process's parent was kept");
    }
}
