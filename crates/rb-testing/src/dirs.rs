//! Temp directories for tests: removed on drop, short paths, one base.
//!
//! A test that needs a directory or a file under the temp dir makes a
//! [`TestDir`] and keeps the guard alive for the length of the test. Building
//! a path from `std::env::temp_dir()` and a unique name leaves the directory
//! behind forever, and a day of gate runs filled `/tmp` with hundreds of
//! thousands of them.
//!
//! Every directory one test process makes sits under a per-process parent in
//! the base, [`rb_sweep::PARENT_PREFIX`] and the process id, made with the
//! owner marker the sweep reads. A process that dies without dropping its
//! directories (a timeout kill, an interrupt, the OOM killer) leaves that
//! one parent behind instead of one directory per test, and the first
//! directory the next test process makes sweeps the parents of processes
//! that no longer run (`rb_sweep::sweep_around`, which [`rb_sweep`] shares
//! with the always-compiled `rb_script::testing` and `rustbucket plugin test`, and
//! `scripts/cargo` mirrors in shell). The scratch roots of
//! `rb_script::testing` nest under the same parent, so one sweep heals a
//! whole run.
//!
//! A build recipe (`scripts/cargo`, which the `just` test recipes run) points
//! `TMPDIR` at a run parent, [`rb_sweep::RUN_PARENT_PREFIX`] and the build
//! script's process id, so the plain `tempfile::tempdir()` calls test code
//! makes land under it too. The base is then that run parent and the layout
//! nests: `<outer>/rb-r<build>/rb-t<test>/…`. The script removes its run
//! parent when it ends; a killed run leaves it, and the sweep beside the
//! base (and the script's own sweep) removes the run parents of runs that no
//! longer run.
//!
//! The base directory is `RB_TEST_TMPDIR`, else `TMPDIR`, else `/tmp`. With
//! `RB_KEEP_TEST_DIRS=1` a directory is kept on drop and its path printed,
//! for debugging, and the sweep stands down.

use std::ffi::{OsStr, OsString};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The most bytes a Unix socket path may have: `sun_path` holds 108 bytes and
/// the last is the terminating NUL.
pub const SOCKET_PATH_LIMIT: usize = 107;

/// The directory test directories are made under: `RB_TEST_TMPDIR`, else
/// `TMPDIR`, else `/tmp`. An empty variable counts as unset. The directory is
/// created when it is missing.
pub fn base_dir() -> PathBuf {
    let base = pick_base(
        std::env::var_os("RB_TEST_TMPDIR"),
        std::env::var_os("TMPDIR"),
    );
    std::fs::create_dir_all(&base)
        .unwrap_or_else(|err| panic!("cannot create the test base {}: {err}", base.display()));
    base
}

fn pick_base(test_tmpdir: Option<OsString>, tmpdir: Option<OsString>) -> PathBuf {
    [test_tmpdir, tmpdir]
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

// `RB_KEEP_TEST_DIRS=1` keeps directories on drop and stands the sweep
// down; the answer lives in `rb_sweep` with the sweep.
use rb_sweep::keep_requested;

/// Fail with a message that names the cause when `path` is too long for a
/// Unix socket to bind. The alternative is the opaque `InvalidInput` error
/// from `bind`, or a daemon that never starts.
pub fn assert_socket_path(path: &Path) {
    let len = path.as_os_str().len();
    assert!(
        len <= SOCKET_PATH_LIMIT,
        "the socket path {} is {len} bytes and a Unix socket path holds at most \
         {SOCKET_PATH_LIMIT}. The test base is {}: set RB_TEST_TMPDIR to a shorter \
         directory, for example /tmp",
        path.display(),
        base_dir().display(),
    );
}

/// The per-process parent in `base`, made with its owner marker on the
/// process's first test directory. That first use also sweeps what dead
/// processes left around the base (`rb_sweep::sweep_around`), unless
/// `RB_KEEP_TEST_DIRS=1` asks to keep everything for debugging.
fn process_parent(base: &Path) -> PathBuf {
    static PARENT: OnceLock<PathBuf> = OnceLock::new();
    PARENT
        .get_or_init(|| {
            if !keep_requested() {
                rb_sweep::sweep_around(base);
            }
            rb_sweep::make_process_parent(base)
                .unwrap_or_else(|err| panic!("cannot make the test process directory: {err}"))
        })
        .clone()
}

/// A directory under the test base that removes itself, and everything in it,
/// when dropped. It derefs to its [`Path`], so `dir.join("x")` and `&dir`
/// work where a path does.
#[derive(Debug)]
pub struct TestDir {
    dir: Option<tempfile::TempDir>,
}

impl TestDir {
    /// A fresh empty directory. The name is short: `rb-` and six characters.
    pub fn new() -> Self {
        Self::with_prefix("rb-")
    }

    /// A fresh empty directory whose name starts with `prefix`. Keep the
    /// prefix short when a socket will live in it, and add it only to tell
    /// directories apart when debugging.
    pub fn with_prefix(prefix: impl AsRef<OsStr>) -> Self {
        // Canonical, so a test that compares paths a tool resolved sees the
        // same text (`/tmp` is a link on some systems).
        let base = base_dir()
            .canonicalize()
            .unwrap_or_else(|err| panic!("cannot resolve the test base: {err}"));
        let dir = make_dir(&process_parent(&base), prefix.as_ref());
        Self { dir: Some(dir) }
    }

    pub fn path(&self) -> &Path {
        self.dir.as_ref().expect("the directory is live").path()
    }

    /// `name` inside the directory, as the path of a socket to bind. Fails
    /// with a message that names the cause when the path is too long.
    pub fn socket(&self, name: impl AsRef<Path>) -> PathBuf {
        let path = self.path().join(name);
        assert_socket_path(&path);
        path
    }

    /// Create `name` (and its parents) inside the directory, and return it.
    pub fn create_dir(&self, name: impl AsRef<Path>) -> PathBuf {
        let path = self.path().join(name);
        std::fs::create_dir_all(&path)
            .unwrap_or_else(|err| panic!("cannot create {}: {err}", path.display()));
        path
    }
}

/// One fresh directory named for `prefix` in `parent`. The last directory of
/// a process takes the parent with it (see [`TestDir`]'s [`Drop`]), so a
/// directory made just then finds the parent gone and makes it again, owner
/// marker included.
fn make_dir(parent: &Path, prefix: &OsStr) -> tempfile::TempDir {
    let make = || tempfile::Builder::new().prefix(prefix).tempdir_in(parent);
    match make() {
        Ok(dir) => dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            rb_sweep::ensure_parent(parent)
                .unwrap_or_else(|err| panic!("cannot make {}: {err}", parent.display()));
            make().unwrap_or_else(|err| panic!("cannot make a test directory: {err}"))
        }
        Err(err) => panic!("cannot make a test directory: {err}"),
    }
}

impl Default for TestDir {
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.path()
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

impl AsRef<OsStr> for TestDir {
    fn as_ref(&self) -> &OsStr {
        self.path().as_os_str()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            drop_dir(dir, keep_requested());
        }
    }
}

/// What dropping a test directory does: remove it, or keep it and print
/// where it is ([`finish`]), and take the per-process parent with it when
/// this was the last directory in it: a live neighbour stops the removal
/// (`rb_sweep::remove_parent_if_empty`).
fn drop_dir(dir: tempfile::TempDir, keep: bool) {
    let parent = if keep {
        None
    } else {
        dir.path()
            .parent()
            .filter(|p| is_process_parent(p))
            .map(Path::to_path_buf)
    };
    finish(dir, keep);
    if let Some(parent) = parent {
        rb_sweep::remove_parent_if_empty(&parent);
    }
}

/// Whether `path` is this process's parent, by name. Only such a directory is
/// removed on drop: never the base, and never a directory that belongs to
/// another process.
fn is_process_parent(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        name == OsStr::new(&format!(
            "{}{}",
            rb_sweep::PARENT_PREFIX,
            std::process::id()
        ))
    })
}

/// Remove `dir`, or keep it and print where it is.
fn finish(dir: tempfile::TempDir, keep: bool) {
    if keep {
        eprintln!("RB_KEEP_TEST_DIRS: kept {}", dir.keep().display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(text: &str) -> Option<OsString> {
        Some(OsString::from(text))
    }

    /// Pretend the sweep's grace period has passed for `path`.
    fn aged(path: &Path) {
        rb_sweep::set_modified_age(
            path,
            rb_sweep::SWEEP_GRACE + std::time::Duration::from_secs(60),
        )
        .unwrap();
    }

    #[test]
    fn a_directory_is_removed_with_its_contents_on_drop() {
        let dir = TestDir::new();
        let path = dir.path().to_path_buf();
        std::fs::create_dir_all(path.join("a/b")).unwrap();
        std::fs::write(path.join("a/b/f"), "x").unwrap();
        assert!(path.is_dir());
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn the_base_is_rb_test_tmpdir_then_tmpdir_then_tmp() {
        assert_eq!(pick_base(os("/a"), os("/b")), PathBuf::from("/a"));
        assert_eq!(pick_base(os(""), os("/b")), PathBuf::from("/b"));
        assert_eq!(pick_base(None, os("/b")), PathBuf::from("/b"));
        assert_eq!(pick_base(None, os("")), PathBuf::from("/tmp"));
        assert_eq!(pick_base(None, None), PathBuf::from("/tmp"));
    }

    #[test]
    fn a_directory_is_made_under_a_per_process_parent_in_the_base() {
        let dir = TestDir::new();
        let parent = dir.path().parent().expect("the process parent");
        assert_eq!(parent.parent(), Some(base_dir().as_path()));
        assert_eq!(
            parent.file_name().unwrap().to_string_lossy(),
            format!("{}{}", rb_sweep::PARENT_PREFIX, std::process::id()),
            "the parent carries the process id"
        );
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("rb-") && name.len() <= 12, "{name}");
    }

    #[test]
    fn dropping_the_last_directory_takes_the_process_parent_with_it() {
        // A parent of this process's name, but in a base of this test's own:
        // the directories the other tests of this process hold in the real
        // base must not keep it alive (or take it away) here.
        let guard = TestDir::new();
        let base = guard.join("base");
        let parent = base.join(format!("{}{}", rb_sweep::PARENT_PREFIX, std::process::id()));
        std::fs::create_dir_all(&parent).unwrap();
        let first = make_dir(&parent, OsStr::new("rb-"));
        let second = make_dir(&parent, OsStr::new("rb-"));

        drop_dir(first, false);

        assert!(parent.is_dir(), "the parent went with a live neighbour");

        drop_dir(second, false);

        assert!(!parent.exists(), "an empty parent outlived its tests");
    }

    /// The sweep `TestDir` runs is `rb_sweep`'s; these tests pin that the
    /// wiring here reaches it with the base it should. The rules themselves
    /// live in `rb-sweep`'s own tests.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_sweep_removes_the_parent_of_a_dead_process() {
        let guard = TestDir::new();
        let base = guard.join("base");
        std::fs::create_dir_all(&base).unwrap();
        // A child that has been waited for is reaped, so no `/proc` entry of
        // it remains: a process that died and left its parent behind, its
        // marker naming it, the grace period past.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let stale = base.join(format!("{}{dead}", rb_sweep::PARENT_PREFIX));
        std::fs::create_dir_all(stale.join("leftover")).unwrap();
        std::fs::write(stale.join("leftover/f"), "x").unwrap();
        std::fs::write(stale.join(rb_sweep::MARKER_NAME), format!("{dead} 1\n")).unwrap();
        aged(&stale);

        rb_sweep::sweep_around(&base);

        assert!(!stale.exists(), "the dead process's parent was kept");
    }

    /// A run parent as the base: the sweep takes the stale run parents
    /// beside it, and never the base this process stands in, even when the
    /// id in its own name belongs to a process that no longer runs.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_sweep_around_a_run_parent_takes_neighbours_not_the_base() {
        let guard = TestDir::new();
        let outer = guard.join("outer");
        let mut first = std::process::Command::new("true").spawn().unwrap();
        let mut second = std::process::Command::new("true").spawn().unwrap();
        let (dead_base, dead_run) = (first.id(), second.id());
        first.wait().unwrap();
        second.wait().unwrap();
        // This process's base is a run parent whose owner is gone, as it is
        // when the build script of a live test run was killed on the way.
        let base = outer.join(format!("{}{dead_base}", rb_sweep::RUN_PARENT_PREFIX));
        let stale = outer.join(format!("{}{dead_run}", rb_sweep::RUN_PARENT_PREFIX));
        let live = outer.join(format!("{}1", rb_sweep::RUN_PARENT_PREFIX));
        std::fs::create_dir_all(base.join("rb-t1")).unwrap();
        std::fs::create_dir_all(stale.join(".tmpABC")).unwrap();
        std::fs::write(stale.join(rb_sweep::MARKER_NAME), format!("{dead_run} 1\n")).unwrap();
        aged(&stale);
        std::fs::create_dir_all(&live).unwrap();

        rb_sweep::sweep_around(&base);

        assert!(
            base.join("rb-t1").is_dir(),
            "the base went with a neighbour"
        );
        assert!(!stale.exists(), "a dead run's parent was kept");
        assert!(live.is_dir(), "a fresh parent was swept");
    }

    #[test]
    fn keeping_leaves_the_directory_behind() {
        let kept = tempfile::Builder::new()
            .prefix("rb-keep-")
            .tempdir_in(base_dir())
            .unwrap();
        let path = kept.path().to_path_buf();
        finish(kept, true);
        assert!(path.is_dir(), "keep removed the directory");
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn a_long_socket_path_fails_with_a_message_about_the_base() {
        let dir = TestDir::new();
        let long = "d".repeat(SOCKET_PATH_LIMIT);
        let err = std::panic::catch_unwind(|| dir.socket(long)).unwrap_err();
        let message = err.downcast_ref::<String>().expect("a formatted message");
        assert!(message.contains("RB_TEST_TMPDIR"), "{message}");
        assert!(message.contains("Unix socket"), "{message}");
        assert!(dir.socket("d.sock").ends_with("d.sock"));
    }

    /// `scripts/leak-check.sh` runs the suite with `RB_LEAK_CHECK_BASE` set to
    /// its private base and expects every test process to see that base as
    /// its temp dir. A wrapper that sets `TMPDIR` for itself would send the
    /// tests elsewhere, and the check would watch an empty directory. The
    /// script runs this test on its own and fails when it did not run.
    #[test]
    fn leak_check_probe_sees_the_private_base() {
        // test-lint: allow(probe-return): outside leak-check there is no base to compare, and leak-check.sh fails when this test did not run
        let Some(base) = std::env::var_os("RB_LEAK_CHECK_BASE") else {
            return;
        };
        let base = PathBuf::from(base);
        assert_eq!(std::env::temp_dir(), base, "std::env::temp_dir");
        assert_eq!(base_dir(), base, "base_dir");
        let guard = tempfile::tempdir().unwrap();
        assert_eq!(guard.path().parent(), Some(base.as_path()), "tempfile");
    }
}
