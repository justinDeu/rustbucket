//! The lock that gives a session one writer.
//!
//! A process owns an exclusive POSIX record lock (`fcntl` `F_SETLK`) on the
//! session directory's `lock` file for as long as it writes the session.
//! The kernel drops the lock when the process ends, so a crash leaves
//! nothing to clean up, and a second process asking for it, a second
//! daemon on the same data directory, gets [`SessionLocked`] at once
//! instead of interleaving appends with the first. The file holds the pid
//! of the holder, to say who it is.
//!
//! A record lock and not `flock`, because the daemon forks all day to run
//! shell commands, and a lock a forked child can hold is a lock this
//! process cannot let go of. An `flock` belongs to the open file
//! description, which the child shares until it `exec`s, so a lock
//! released a moment ago still read as held, by a pid that was our own.
//! A record lock belongs to the process and is not inherited across
//! `fork`, so the descriptor copy a child holds between `fork` and `exec`
//! never keeps it alive after this process lets go.
//!
//! A record lock also does not conflict within one process, so an
//! in-process registry of the lock paths this process holds
//! ([`rb_tools::locked_paths`]) gives the tasks of one daemon the
//! exclusivity one `flock` gave. And a record lock is dropped when the
//! process closes *any* descriptor of the file, so the registry is asked
//! before the file is even opened, the file is opened only by
//! [`try_acquire`] and held only through [`SessionLock`], and the file
//! tools and `rb.fs` refuse a held path instead of opening it.

use crate::session::layout::LOCK_FILE;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// A session another process is writing.
#[derive(Debug)]
pub struct SessionLocked {
    pub session_id: String,
    /// The process that holds the lock, when its pid could be read.
    pub holder: Option<u32>,
    pub lock_path: PathBuf,
}

impl std::fmt::Display for SessionLocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session {} is open in another process", self.session_id)?;
        if let Some(pid) = self.holder {
            write!(f, " (pid {pid})")?;
        }
        write!(
            f,
            ". Close it there first, or open a copy with a fork. Lock: {}",
            self.lock_path.display()
        )
    }
}

impl std::error::Error for SessionLocked {}

/// The held lock. Dropping it releases the lock.
#[derive(Debug)]
pub(super) struct SessionLock {
    /// The registry key, taken back out on drop.
    path: PathBuf,
    /// The descriptor the lock lives on. Closed by [`Drop`] before the
    /// path leaves the registry.
    file: Option<File>,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        // The descriptor first: the lock goes with it, and only then may
        // the path leave the registry, so no other task inserts and then
        // fails against a lock this guard is about to release.
        self.file = None;
        rb_tools::locked_paths::release(&self.path);
    }
}

/// Sleeps between attempts of [`acquire`]: 2, 4, ... 64 ms, about 126 ms in
/// all.
fn waits() -> impl Iterator<Item = std::time::Duration> {
    std::iter::successors(Some(2u64), |ms| Some(ms * 2))
        .take_while(|ms| *ms <= 64)
        .map(std::time::Duration::from_millis)
}

/// Take the lock of the session in `dir`, making the directory if it is
/// not there. A holder that lets go on its own shortly, such as a daemon
/// shutting down, is waited out; a lock that stays held fails with
/// [`SessionLocked`].
pub(super) async fn acquire(dir: &Path, session_id: &str) -> anyhow::Result<SessionLock> {
    for wait in waits() {
        match try_acquire(dir, session_id) {
            Err(e) if e.is::<SessionLocked>() => tokio::time::sleep(wait).await,
            other => return other,
        }
    }
    try_acquire(dir, session_id)
}

/// [`acquire`] for a thread that may block, such as the move out of the old
/// layout.
pub(super) fn acquire_blocking(dir: &Path, session_id: &str) -> anyhow::Result<SessionLock> {
    for wait in waits() {
        match try_acquire(dir, session_id) {
            #[expect(
                clippy::disallowed_methods,
                reason = "a blocking retry for a sync thread: a holder in this process is only in the registry and one in another process is a file lock, neither notifies, and the wait is bounded at about 126 ms"
            )]
            Err(e) if e.is::<SessionLocked>() => std::thread::sleep(wait),
            other => return other,
        }
    }
    try_acquire(dir, session_id)
}

/// One attempt at the lock of the session in `dir`. Does not wait.
pub(super) fn try_acquire(dir: &Path, session_id: &str) -> anyhow::Result<SessionLock> {
    std::fs::create_dir_all(dir)?;
    let lock_path = dir.join(LOCK_FILE);
    // The registry key is the canonical path, so two spellings of one
    // session are one entry the way one inode is one lock.
    let path = std::fs::canonicalize(dir)?.join(LOCK_FILE);
    // The registry is asked before the file is opened: a record lock does
    // not conflict within the process, and closing a descriptor of a file
    // this process has locked would drop the lock.
    if !rb_tools::locked_paths::hold(&path) {
        return Err(SessionLocked {
            session_id: session_id.to_string(),
            holder: Some(std::process::id()),
            lock_path,
        }
        .into());
    }
    let mut file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(e) => {
            // The path was claimed above and no lock exists to release it
            // later: leaving it would hold the session against every
            // attempt after the file can be opened again.
            rb_tools::locked_paths::release(&path);
            return Err(e.into());
        }
    };
    match set_write_lock(&file) {
        Ok(()) => {}
        Err(e) if is_held(&e) => {
            let mut text = String::new();
            let _ = file.read_to_string(&mut text);
            rb_tools::locked_paths::release(&path);
            return Err(SessionLocked {
                session_id: session_id.to_string(),
                holder: text.trim().parse().ok(),
                lock_path,
            }
            .into());
        }
        Err(e) => {
            rb_tools::locked_paths::release(&path);
            return Err(e.into());
        }
    }
    // Who holds it is for the next process's error message. Failing to say
    // so does not weaken the lock.
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = write!(file, "{}", std::process::id());
    Ok(SessionLock {
        path,
        file: Some(file),
    })
}

/// Own the whole file for this process with a write record lock. The lock
/// belongs to the process: it is not inherited across `fork`, and the
/// kernel drops it when the process ends.
fn set_write_lock(file: &File) -> std::io::Result<()> {
    let lock = libc::flock {
        l_type: libc::F_WRLCK as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    // SAFETY: `fcntl` with `F_SETLK` over an open descriptor, with the
    // lock record on the stack beside it, is a plain syscall.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A lock attempt that met another process's lock.
fn is_held(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EAGAIN) | Some(libc::EACCES)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    /// A lock file that cannot be opened fails the attempt and does not
    /// keep the session held: once the file can be opened again, the lock
    /// is taken.
    #[test]
    fn a_lock_file_that_cannot_be_opened_does_not_hold_the_session() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the lock file belongs fails the open for any
        // user, root included.
        std::fs::create_dir(dir.path().join(LOCK_FILE)).unwrap();
        let error = try_acquire(dir.path(), "s").expect_err("the open fails");
        assert!(!error.is::<SessionLocked>(), "{error:#}");
        std::fs::remove_dir(dir.path().join(LOCK_FILE)).unwrap();
        try_acquire(dir.path(), "s").expect("nothing holds the session");
    }

    /// Real time: the holder lets go 10 real milliseconds later, which a
    /// virtual clock would wait out instantly. The release is early against
    /// the wait, so a slow machine can only make the test wait less, never
    /// fail.
    #[tokio::test]
    async fn a_lock_let_go_a_moment_later_is_taken() {
        // What a process letting go of a session while another task opens
        // it looks like.
        let dir = tempfile::tempdir().unwrap();
        let held = try_acquire(dir.path(), "s").unwrap();
        std::thread::spawn(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test sleeps instead of waiting on a signal"
            )]
            std::thread::sleep(std::time::Duration::from_millis(10));
            drop(held);
        });
        acquire(dir.path(), "s")
            .await
            .expect("the wait outlasts it");
    }

    /// On the virtual clock: nothing lets go, so the wait is only counted.
    #[tokio::test(start_paused = true)]
    async fn a_lock_that_stays_held_is_reported_with_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let _held = try_acquire(dir.path(), "s").unwrap();
        let began = tokio::time::Instant::now();
        let err = acquire(dir.path(), "s").await.expect_err("still held");
        assert!(began.elapsed() < std::time::Duration::from_secs(2));
        let locked = err.downcast_ref::<SessionLocked>().expect("typed");
        assert_eq!(locked.holder, Some(std::process::id()));
        assert_eq!(locked.lock_path, dir.path().join(LOCK_FILE));
    }

    /// A forked child of this process, stuck between `fork` and `exec`.
    ///
    /// The child runs `in_child` first, there where only async-signal-safe
    /// calls are allowed, then says it is there and waits to be let go. So
    /// `check` runs while a real fork of this process holds copies of its
    /// open descriptors, which is what a spawn with a `pre_exec` closure
    /// looks like on its way up. The child is let go, execs and is waited
    /// for before this returns.
    fn with_forked_child_before_exec<C, R>(in_child: C, check: impl FnOnce() -> R) -> R
    where
        C: FnMut() -> std::io::Result<()> + Send + Sync + 'static,
    {
        // What one end of the pair writes the other reads, so each side
        // keeps to its own end: the child says it is there and then waits
        // for go on its copy of `ours`, and this process listens and then
        // answers on `theirs`. Reading the other end would eat this side's
        // own words.
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut in_child = in_child;
        let childs_end = ours.as_raw_fd();
        let mut command = Command::new("true");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            // SAFETY: the closure runs between fork and exec and calls only
            // `in_child`'s syscalls and `write` and `read`, all of which
            // are async-signal-safe. It allocates nothing.
            command.pre_exec(move || {
                in_child()?;
                // SAFETY: `write` on an inherited socket descriptor.
                let byte = [1u8];
                if libc::write(childs_end, byte.as_ptr().cast(), 1) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // SAFETY: `read` on the same inherited descriptor.
                let mut byte = [0u8];
                if libc::read(childs_end, byte.as_mut_ptr().cast(), 1) != 1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // The fork path returns from `spawn` only once the child has exec'd,
        // so the spawn sits on a thread of its own while `check` runs here.
        let spawned =
            std::thread::spawn(move || command.spawn().and_then(|mut child| child.wait()));
        // A child that fails before it can speak would leave this read
        // waiting forever, this side holding both ends, so it is bounded.
        theirs
            .set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .unwrap();
        let mut said = [0u8];
        theirs
            .read_exact(&mut said)
            .expect("the child says it is there");
        let result = check();
        let _ = theirs.write_all(&said);
        let status = spawned.join().expect("the spawn thread").expect("spawned");
        assert!(status.success(), "{status:?}");
        result
    }

    /// Real time: the fork and its exec are real milliseconds apart.
    #[test]
    fn a_fork_on_its_way_to_exec_does_not_keep_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let held = try_acquire(dir.path(), "s").unwrap();
        with_forked_child_before_exec(
            || Ok(()),
            || {
                drop(held);
                // One attempt, no waiting: the child still holds a copy of
                // the descriptor, and the lock is still this process's to
                // take back. An `flock` here would be held by that copy.
                try_acquire(dir.path(), "s").expect("the lock is free the moment it is let go");
            },
        );
    }

    /// Real time: another process holds the lock for real milliseconds.
    #[test]
    fn a_lock_held_by_another_process_is_reported_and_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOCK_FILE);
        drop(try_acquire(dir.path(), "s").unwrap());
        // A blank file: a failed acquire has no pid to name.
        File::create(&path).unwrap();
        let file = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        with_forked_child_before_exec(
            move || {
                // `open` and `fcntl` are async-signal-safe. The lock goes
                // when the child execs and exits; the descriptor is
                // `O_CLOEXEC` and needs no closing here.
                // SAFETY: `open` of a path this test made, for writing.
                let fd = unsafe { libc::open(file.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
                if fd == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                let lock = libc::flock {
                    l_type: libc::F_WRLCK as libc::c_short,
                    l_whence: libc::SEEK_SET as libc::c_short,
                    l_start: 0,
                    l_len: 0,
                    l_pid: 0,
                };
                // SAFETY: `fcntl` with `F_SETLK` on the descriptor above.
                if unsafe { libc::fcntl(fd, libc::F_SETLK, &lock) } == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            },
            || {
                let err = try_acquire(dir.path(), "s").expect_err("another process holds it");
                let locked = err.downcast_ref::<SessionLocked>().expect("typed");
                assert_eq!(locked.holder, None, "the file names nobody");
            },
        );
        // The child has exec'd and ended: the kernel has let go of its
        // lock, and the failed attempt took nothing with it.
        try_acquire(dir.path(), "s").expect("the lock is free again");
    }
}
