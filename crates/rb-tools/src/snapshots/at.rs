//! The file operations of a restore, done through directory descriptors.
//!
//! Every write and removal a restore makes in the workspace goes through
//! descriptors opened one component at a time from the workspace root,
//! each with `O_NOFOLLOW`: a parent that is (or became) a symlink fails the
//! open instead of being followed, so a directory swapped for a link
//! between a check and the write cannot carry the write outside the tree.
//! The last component is never followed either: a removal unlinks the
//! entry itself, and a write lands as a new file renamed over the entry.
//! A write is durable before it is called done, flushed a whole file
//! system at a time ([`Dir::sync_filesystem`]): the restore writes all of
//! its new files, flushes, renames each into place, and flushes again
//! before it reports done. No rename lands before the data it names is on
//! disk, so a machine that goes down mid-restore leaves either the old file
//! or the new one at each path, never a half-written one.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// The flags every directory is opened with: no symlink followed.
const DIR_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// A path component (or path) as a C string. A NUL inside is no name a
/// file system has.
fn cstr(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL byte in a path"))
}

/// Set the thread's errno to 0, the mark that tells a NULL from
/// [`libc::readdir`] apart: an error leaves one behind, the end of the
/// directory leaves the 0. glibc names the location `__errno_location`,
/// the BSDs and Apple's libc `__error`.
#[cfg(target_os = "linux")]
unsafe fn clear_errno() {
    // SAFETY: the location is per-thread and writable.
    unsafe { *libc::__errno_location() = 0 };
}

#[cfg(not(target_os = "linux"))]
unsafe fn clear_errno() {
    // SAFETY: the location is per-thread and writable.
    unsafe { *libc::__error() = 0 };
}

/// `readdir`, or the failure a test asked for. Tests only, and only where
/// the errno location is reachable (Linux): one request, on this thread,
/// to fail the next read with `EIO`, to prove a NULL from `readdir` is an
/// error and not the end of the directory.
unsafe fn readdir_or_fail(stream: *mut libc::DIR) -> *mut libc::dirent {
    #[cfg(all(test, target_os = "linux"))]
    if FAIL_NEXT_READDIR.take() {
        // SAFETY: the location is per-thread and writable, and the mark
        // an error leaves for the caller to read.
        unsafe { *libc::__errno_location() = libc::EIO };
        return std::ptr::null_mut();
    }
    // SAFETY: a stream fdopendir opened.
    unsafe { libc::readdir(stream) }
}

// Test-only: make the next `readdir` on this thread answer NULL with
// `EIO`. See [`readdir_or_fail`].
#[cfg(all(test, target_os = "linux"))]
std::thread_local! {
    static FAIL_NEXT_READDIR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A libc return value as a result.
fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// A libc call that may be interrupted: retried while it fails with
/// `EINTR`, a signal's way of saying "try again", which is not a failure
/// of the call. [`Dir::names`] aside (its error rides on `errno`), every
/// raw call here goes through this.
fn retry(mut call: impl FnMut() -> libc::c_int) -> io::Result<libc::c_int> {
    loop {
        match check(call()) {
            Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
            other => return other,
        }
    }
}

/// What identifies a file's state without reading it: which inode it is,
/// its type and size, and when its content and its inode last changed. A
/// write of any kind moves the change time, which no user call can set, so
/// two equal ids a moment apart mean nothing was written in between (to the
/// timestamp granularity of the file system).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StatId {
    dev: u64,
    ino: u64,
    mode: u32,
    size: i64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl StatId {
    fn of(stat: &libc::stat) -> Self {
        Self {
            dev: stat.st_dev,
            ino: stat.st_ino,
            mode: stat.st_mode,
            size: stat.st_size,
            mtime: (stat.st_mtime, stat.st_mtime_nsec),
            ctime: (stat.st_ctime, stat.st_ctime_nsec),
        }
    }

    pub(super) fn is_dir(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }

    fn is_link(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFLNK
    }
}

/// An open directory of the workspace.
pub(super) struct Dir {
    fd: OwnedFd,
}

impl Dir {
    /// The directory at `path`, which must not be a symlink itself.
    pub(super) fn open(path: &Path) -> io::Result<Dir> {
        use std::os::unix::ffi::OsStrExt as _;
        let path = cstr(path.as_os_str().as_bytes())?;
        // SAFETY: a valid C string; the descriptor is owned on success.
        let fd = retry(|| unsafe { libc::open(path.as_ptr(), DIR_FLAGS) })?;
        // SAFETY: `fd` was just opened and is owned by nothing else.
        Ok(Dir {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    /// A second handle on the same directory.
    pub(super) fn try_clone(&self) -> io::Result<Dir> {
        Ok(Dir {
            fd: self.fd.try_clone()?,
        })
    }

    fn raw(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// The directory `name` inside this one, never through a symlink.
    pub(super) fn child(&self, name: &[u8]) -> io::Result<Dir> {
        let name = cstr(name)?;
        // SAFETY: a valid descriptor and C string.
        let fd = retry(|| unsafe { libc::openat(self.raw(), name.as_ptr(), DIR_FLAGS) })?;
        // SAFETY: `fd` was just opened and is owned by nothing else.
        Ok(Dir {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    /// Make the directory `name` here; one already there is fine.
    pub(super) fn make_child(&self, name: &[u8]) -> io::Result<()> {
        let name = cstr(name)?;
        // SAFETY: a valid descriptor and C string.
        match retry(|| unsafe { libc::mkdirat(self.raw(), name.as_ptr(), 0o777) }) {
            Ok(_) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The state of the entry `name`, its last component not followed;
    /// `None` when there is none.
    pub(super) fn stat(&self, name: &[u8]) -> io::Result<Option<StatId>> {
        let name = cstr(name)?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: a valid descriptor, C string and out pointer.
        let ret = retry(|| unsafe {
            libc::fstatat(
                self.raw(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        });
        match ret {
            Ok(_) => {
                // SAFETY: fstatat filled it in.
                let stat = unsafe { stat.assume_init() };
                Ok(Some(StatId::of(&stat)))
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Remove the entry `name` — a file or a symlink, never followed.
    pub(super) fn unlink(&self, name: &[u8]) -> io::Result<()> {
        let name = cstr(name)?;
        // SAFETY: a valid descriptor and C string.
        retry(|| unsafe { libc::unlinkat(self.raw(), name.as_ptr(), 0) }).map(|_| ())
    }

    /// Remove the empty directory `name`.
    fn rmdir(&self, name: &[u8]) -> io::Result<()> {
        let name = cstr(name)?;
        // SAFETY: a valid descriptor and C string.
        retry(|| unsafe { libc::unlinkat(self.raw(), name.as_ptr(), libc::AT_REMOVEDIR) })
            .map(|_| ())
    }

    /// Rename `from` to `to`, both in this directory, replacing what `to`
    /// names (a file or a symlink, never followed) in one step. Not flushed
    /// here: a restore flushes every file system it touched once, after its
    /// last rename ([`Dir::sync_filesystem`]), and only then calls itself
    /// done.
    pub(super) fn rename(&self, from: &[u8], to: &[u8]) -> io::Result<()> {
        let (from, to) = (cstr(from)?, cstr(to)?);
        // SAFETY: valid descriptors and C strings.
        retry(|| unsafe { libc::renameat(self.raw(), from.as_ptr(), self.raw(), to.as_ptr()) })
            .map(|_| ())
    }

    /// The device this directory is on: what tells two file systems apart
    /// for [`Dir::sync_filesystem`].
    pub(super) fn device(&self) -> io::Result<u64> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: a valid descriptor and out pointer.
        retry(|| unsafe { libc::fstat(self.raw(), stat.as_mut_ptr()) })?;
        // SAFETY: fstat filled it in.
        let stat = unsafe { stat.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        Ok(stat.st_dev as u64)
    }

    /// Flush everything the file system holding this directory has not
    /// yet written — every file's data, every directory entry — in one
    /// call. A restore calls it twice per file system it touched: once
    /// after its new files are written and before any is renamed into
    /// place, so no rename can land a name on data the disk does not hold,
    /// and once after the last rename, before the restore is reported
    /// done. One `syncfs` is far cheaper than a flush per file: on btrfs
    /// here, 0.1 s against 3.4 s for 500 files.
    pub(super) fn sync_filesystem(&self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: a valid descriptor.
            retry(|| unsafe { libc::syncfs(self.raw()) }).map(|_| ())
        }
        #[cfg(not(target_os = "linux"))]
        {
            // No per-file-system flush off Linux: flush them all.
            // SAFETY: no arguments.
            unsafe { libc::sync() };
            Ok(())
        }
    }

    /// A new file here under a name no one else uses, made by `fill` — a
    /// regular file of `content`'s bytes, executable when `exec`, or a
    /// symlink — and the name it has. The process umask applies, as it
    /// does to git's own checkout.
    pub(super) fn create_temp(&self, fill: &mut Fill<'_>) -> io::Result<Vec<u8>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let name = format!(
                ".rb-restore-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )
            .into_bytes();
            let made = match fill {
                Fill::File { content, exec } => self.create_file(&name, &mut **content, *exec),
                Fill::Link(target) => self.create_symlink(&name, target),
            };
            match made {
                Ok(()) => return Ok(name),
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// A new file here under `name`, of `content`'s bytes. Not flushed
    /// here: the restore flushes the file system once before it renames
    /// any of its new files into place ([`Dir::sync_filesystem`]).
    fn create_file(&self, name: &[u8], content: &mut dyn io::Read, exec: bool) -> io::Result<()> {
        let c_name = cstr(name)?;
        let mode: libc::c_uint = if exec { 0o777 } else { 0o666 };
        // SAFETY: a valid descriptor and C string.
        let fd = retry(|| unsafe {
            libc::openat(
                self.raw(),
                c_name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode,
            )
        })?;
        // SAFETY: `fd` was just opened and is owned by nothing else.
        let mut file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        if let Err(e) = io::copy(content, &mut file) {
            drop(file);
            let _ = self.unlink(name);
            return Err(e);
        }
        Ok(())
    }

    fn create_symlink(&self, name: &[u8], target: &[u8]) -> io::Result<()> {
        let (name, target) = (cstr(name)?, cstr(target)?);
        // SAFETY: a valid descriptor and C strings. A symlink's target is
        // in its entry, which the restore's file system flush carries.
        retry(|| unsafe { libc::symlinkat(target.as_ptr(), self.raw(), name.as_ptr()) }).map(|_| ())
    }

    /// The target of the symlink `name` here, as its bytes.
    fn read_link(&self, name: &[u8]) -> io::Result<Vec<u8>> {
        let name = cstr(name)?;
        let mut buf = vec![0u8; 256];
        loop {
            // SAFETY: a valid descriptor and C string, and a buffer of
            // `buf.len()` bytes.
            let len = loop {
                let len = unsafe {
                    libc::readlinkat(
                        self.raw(),
                        name.as_ptr(),
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                    )
                };
                if len >= 0 {
                    break len as usize;
                }
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::EINTR) {
                    return Err(e);
                }
            };
            // A target that filled the buffer may have been cut short.
            if len < buf.len() {
                buf.truncate(len);
                return Ok(buf);
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    /// The names in this directory, `.` and `..` aside. `readdir` answers
    /// NULL both at the end of the directory and on failure, and only
    /// `errno` tells them apart: an error is returned, never read as an
    /// empty directory — a walk that stopped early would leave entries a
    /// removal then claims are not in any snapshot.
    fn names(&self) -> io::Result<Vec<Vec<u8>>> {
        // SAFETY: a valid descriptor; the duplicate is handed to the stream.
        let dup = check(unsafe { libc::fcntl(self.raw(), libc::F_DUPFD_CLOEXEC, 0) })?;
        // SAFETY: `dup` is a directory descriptor nothing else owns.
        let stream = unsafe { libc::fdopendir(dup) };
        if stream.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: the stream did not take it.
            unsafe { libc::close(dup) };
            return Err(e);
        }
        let mut names = Vec::new();
        loop {
            // SAFETY: the location is per-thread and writable.
            unsafe { clear_errno() };
            // SAFETY: a stream fdopendir opened.
            let entry = unsafe { readdir_or_fail(stream) };
            if entry.is_null() {
                // errno left at 0 is the end; anything else is an error.
                let error = io::Error::last_os_error();
                if error.raw_os_error().is_some_and(|errno| errno != 0) {
                    // SAFETY: the stream is ours, closed once.
                    unsafe { libc::closedir(stream) };
                    return Err(error);
                }
                break;
            }
            // SAFETY: readdir's entry holds a NUL-terminated name.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                names.push(name.to_vec());
            }
        }
        // SAFETY: the stream is ours, closed once.
        unsafe { libc::closedir(stream) };
        Ok(names)
    }

    /// Remove the directory `name` and everything under it, where `rel` is
    /// its path in the workspace: only while every file under it is one
    /// `removable` allows — anything else stops the removal and is named.
    /// Nothing under it is followed.
    pub(super) fn remove_tree(
        &self,
        name: &[u8],
        rel: &[u8],
        removable: &dyn Fn(&[u8]) -> bool,
    ) -> Result<(), String> {
        let shown = String::from_utf8_lossy(rel).into_owned();
        let dir = self.child(name).map_err(|e| format!("{shown}: {e}"))?;
        for entry in dir.names().map_err(|e| format!("{shown}: {e}"))? {
            let mut below = rel.to_vec();
            below.push(b'/');
            below.extend_from_slice(&entry);
            let state = dir.stat(&entry).map_err(|e| format!("{shown}: {e}"))?;
            match state {
                Some(state) if state.is_dir() => dir.remove_tree(&entry, &below, removable)?,
                Some(_) => {
                    if !removable(&below) {
                        return Err(format!(
                            "{} is in no snapshot",
                            String::from_utf8_lossy(&below)
                        ));
                    }
                    dir.unlink(&entry)
                        .map_err(|e| format!("{}: {e}", String::from_utf8_lossy(&below)))?;
                }
                None => {}
            }
        }
        self.rmdir(name).map_err(|e| format!("{shown}: {e}"))
    }
}

/// What a new entry is made of: a regular file's bytes, or a symlink's
/// target.
pub(super) enum Fill<'a> {
    File {
        content: &'a mut dyn io::Read,
        exec: bool,
    },
    Link(&'a [u8]),
}

/// Whether `name` is one of [`Dir::create_temp`]'s names, and the process
/// id it names: `.rb-restore-<pid>-<n>`, `pid` and `n` digits only. A
/// crash between the temp's creation and its rename leaves such a name in
/// the workspace; nothing of the harness's may take it for content —
/// snapshots leave it out, an isolated child's diff drops it — and a sweep
/// removes it once its process is gone.
pub(super) fn temp_pid(name: &[u8]) -> Option<u32> {
    let rest = name.strip_prefix(b".rb-restore-")?;
    let split = rest.iter().position(|byte| *byte == b'-')?;
    let (pid, n) = rest.split_at(split);
    let digits = |part: &[u8]| !part.is_empty() && part.iter().all(|b| b.is_ascii_digit());
    if !digits(pid) || !digits(&n[1..]) {
        return None;
    }
    std::str::from_utf8(pid).ok()?.parse().ok()
}

/// Where a walk to a path's parent ended.
pub(super) enum Reach {
    /// The parent, opened.
    Dir(Dir),
    /// A component on the way is a symlink or no directory.
    Blocked,
    /// A component on the way is not there (and was not to be made).
    Missing,
}

/// The parent directory of `path` (bytes, `/` apart) under `root`, opened
/// component by component without following a symlink, and the last
/// component. `make` creates the missing directories on the way.
pub(super) fn reach<'p>(root: &Dir, path: &'p [u8], make: bool) -> io::Result<(Reach, &'p [u8])> {
    let mut parts: Vec<&[u8]> = path
        .split(|byte| *byte == b'/')
        .filter(|part| !part.is_empty())
        .collect();
    let Some(name) = parts.pop() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "an empty path"));
    };
    let mut at: Option<Dir> = None;
    for part in parts {
        let parent = at.as_ref().unwrap_or(root);
        let opened = match parent.child(part) {
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) && make => {
                parent.make_child(part)?;
                parent.child(part)
            }
            other => other,
        };
        match opened {
            Ok(dir) => at = Some(dir),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                return Ok((Reach::Blocked, name));
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                return Ok((Reach::Missing, name));
            }
            Err(e) => return Err(e),
        }
    }
    let dir = match at {
        Some(dir) => dir,
        None => Dir {
            fd: root.fd.try_clone()?,
        },
    };
    Ok((Reach::Dir(dir), name))
}

/// A symlink [`links_under`] found: its path below the root and its
/// target, as bytes.
pub(super) type LinkFound = (Vec<u8>, Vec<u8>);

/// Every symlink under `root`, as its path below `root` and its target,
/// found by a walk that opens each directory from its parent's
/// descriptor without following a link, `.git` directories aside. A
/// directory swapped for a link mid-walk fails its open, and the walk with
/// it. More than `limit` entries is an error: a tree the walk did not see
/// whole is not answered for.
pub(super) fn links_under(root: &Path, limit: usize) -> Result<Vec<LinkFound>, String> {
    let shown =
        |rel: &[u8], e: io::Error| format!("{} cannot be read: {e}", String::from_utf8_lossy(rel));
    let top = Dir::open(root).map_err(|e| format!("{} cannot be read: {e}", root.display()))?;
    let mut stack: Vec<(Dir, Vec<u8>)> = vec![(top, Vec::new())];
    let mut links = Vec::new();
    let mut seen = 0usize;
    while let Some((dir, rel)) = stack.pop() {
        for name in dir.names().map_err(|e| shown(&rel, e))? {
            seen += 1;
            if seen > limit {
                return Err(format!(
                    "more than {limit} entries stand under the workspace"
                ));
            }
            let mut below = rel.clone();
            if !below.is_empty() {
                below.push(b'/');
            }
            below.extend_from_slice(&name);
            let Some(state) = dir.stat(&name).map_err(|e| shown(&below, e))? else {
                continue;
            };
            if state.is_dir() {
                // `.git` is the repository's own machinery: no link of the
                // user's stands in it, and walking it spends the bound.
                if name != b".git" {
                    let child = dir.child(&name).map_err(|e| shown(&below, e))?;
                    stack.push((child, below));
                }
            } else if state.is_link() {
                let target = dir.read_link(&name).map_err(|e| shown(&below, e))?;
                links.push((below, target));
            }
        }
    }
    Ok(links)
}

/// The state of `path` under `root` as a write or removal would find it:
/// `None` when nothing is there or the walk to it does not reach plain
/// directories all the way — a path a restore would not touch through
/// such a parent, and one a parent made plain later finds empty.
pub(super) fn state_of(root: &Dir, path: &[u8]) -> io::Result<Option<StatId>> {
    match reach(root, path, false)? {
        (Reach::Dir(dir), name) => dir.stat(name),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names of a directory, whole: a working `readdir` walks to the
    /// end and leaves nothing out.
    #[test]
    fn names_lists_the_entries() {
        let dir = rb_testing::TestDir::new();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let root = Dir::open(dir.path()).unwrap();
        let mut names = root.names().unwrap();
        names.sort();
        assert_eq!(names, vec![b"a.txt".to_vec(), b"sub".to_vec()]);
    }

    /// A NULL from `readdir` with an errno is an error, never the end of
    /// the directory: a walk that stopped early would call a directory it
    /// could not read empty, and a removal would then take what it never
    /// saw for content no snapshot holds.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_readdir_error_is_an_error_not_the_end_of_the_directory() {
        let dir = rb_testing::TestDir::new();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let root = Dir::open(dir.path()).unwrap();
        FAIL_NEXT_READDIR.with(|fail| fail.set(true));
        let error = root
            .names()
            .expect_err("a failed read is not an empty directory");
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }
}
