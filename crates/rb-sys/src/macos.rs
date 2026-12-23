//! macOS: libproc, sysctl and kqueue.
//!
//! No machine in CI runs this file. `cargo clippy --target
//! aarch64-apple-darwin -p rb-sys` type-checks it, and the tests of this
//! crate are what to run first on a Mac. What was written from the manual
//! and has never run, most doubtful first:
//!
//! - `poll` on the kqueue of [`open_process`]. `Process::has_exited`,
//!   `wait_exit` and the check before a signal all stand on it.
//! - The exit event can arrive an instant before the process shows as a
//!   zombie, so the test that expects `Zombie` right after `wait_exit` may
//!   need to wait for the state.
//! - [`environ`]: where the environment ends inside `KERN_PROCARGS2`, and
//!   the empty answer the kernel gives for a protected system binary
//!   (`/bin/cat`, which the tests spawn).
//! - [`sync_filesystem`]: `fsync_volume_np` is declared here by hand.

use crate::process::State;
use crate::{check, cstr};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

pub(crate) fn set_errno(value: i32) {
    // SAFETY: the location is per-thread and writable.
    unsafe { *libc::__error() = value };
}

/// The system allocator returns free pages on its own.
pub(crate) fn release_freed_heap() {}

fn bsd_info(pid: libc::pid_t) -> io::Result<libc::proc_bsdinfo> {
    // SAFETY: the struct is plain integers and byte arrays, for which all
    // zeroes is a value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // The argument 1 asks for a zombie's entry too.
    // SAFETY: the buffer is `size` bytes of a `proc_bsdinfo`.
    let written =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 1, (&raw mut info).cast(), size) };
    if written != size {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// Called for a pid that just took a signal. Should libproc still report
/// nothing for it (`ESRCH`), the caller signals again: a pid that takes a
/// signal and has no entry is a zombie.
pub(crate) fn state(pid: libc::pid_t) -> io::Result<State> {
    match bsd_info(pid) {
        Ok(info) if info.pbi_status == libc::SZOMB => Ok(State::Zombie),
        Ok(_) => Ok(State::Running),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
            // SAFETY: signal 0 delivers nothing; it only checks the pid.
            if unsafe { libc::kill(pid, 0) } == 0 {
                Ok(State::Zombie)
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

/// No process table to read beside what a signal says.
pub(crate) fn listed(_pid: libc::pid_t) -> bool {
    false
}

/// A string the kernel reports by name.
fn sysctl_string(name: &std::ffi::CStr) -> io::Result<String> {
    let mut size: libc::size_t = 0;
    // SAFETY: a NULL buffer asks for the size alone.
    check(unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    })?;
    let mut bytes = vec![0u8; size];
    // SAFETY: the buffer holds `size` bytes, and the call writes how many
    // it used back to `size`.
    check(unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    })?;
    bytes.truncate(size);
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The boot session and the start time, to the microsecond.
pub(crate) fn start_id(pid: libc::pid_t) -> io::Result<String> {
    let info = bsd_info(pid)?;
    let boot = sysctl_string(c"kern.bootsessionuuid")?;
    Ok(format!(
        "{boot}:{}.{:06}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    ))
}

/// The NUL-separated `NAME=value` block, cut out of `KERN_PROCARGS2`
/// ([`crate::process::environ_of_procargs`]).
///
/// The kernel answers for a protected system binary with no environment at
/// all. No process Rustbucket asks about runs without a variable, so an
/// empty answer is reported as "withheld" and never as an empty
/// environment.
pub(crate) fn environ(pid: libc::pid_t) -> io::Result<Vec<u8>> {
    let mut limit: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let mut name = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: a two-level name and an int to hold the answer.
    check(unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            name.len() as libc::c_uint,
            (&raw mut limit).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    })?;
    let mut block = vec![0u8; limit.max(0) as usize];
    let mut size = block.len();
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: the buffer holds `size` bytes, and the call writes how many
    // it used back to `size`.
    check(unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            name.len() as libc::c_uint,
            block.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    })?;
    block.truncate(size);
    match crate::process::environ_of_procargs(&block) {
        Some([]) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("the system withheld the environment of process {pid}"),
        )),
        Some(environ) => Ok(environ.to_vec()),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the arguments of process {pid} are cut short"),
        )),
    }
}

pub(crate) fn open_process(pid: libc::pid_t) -> io::Result<OwnedFd> {
    // SAFETY: kqueue takes nothing and returns a new descriptor or -1.
    let queue = check(unsafe { libc::kqueue() })?;
    // SAFETY: the call returned a fresh descriptor that this owns.
    let queue = unsafe { OwnedFd::from_raw_fd(queue) };
    // SAFETY: a valid descriptor.
    check(unsafe { libc::fcntl(queue.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    let watch = libc::kevent {
        ident: pid as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // The exit is registered and never read, so the queue stays readable
    // from the exit on. A pid that is gone fails here with ESRCH.
    // SAFETY: one change, no event buffer, no timeout.
    check(unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            &watch,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    })?;
    Ok(queue)
}

pub(crate) fn signal_process(
    fd: BorrowedFd<'_>,
    pid: libc::pid_t,
    signal: libc::c_int,
) -> io::Result<()> {
    // A process that exited may have been collected, and its pid given to
    // another. See `Process::signal` for the window that remains.
    if crate::process::readable(fd, std::time::Duration::ZERO)? {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }
    // SAFETY: kill takes a pid and a signal.
    check(unsafe { libc::kill(pid, signal) }).map(|_| ())
}

pub(crate) fn die_with_parent(_command: &mut std::process::Command) -> bool {
    false
}

pub(crate) fn close_on_exec_from(first: RawFd) -> io::Result<()> {
    // SAFETY: getdtablesize takes nothing.
    let limit = unsafe { libc::getdtablesize() };
    for fd in first..limit {
        // A number that is no open descriptor fails with EBADF, which is
        // the answer wanted for it.
        // SAFETY: fcntl on any number is sound.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok(())
}

pub(crate) fn clone_file(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (cstr(from)?, cstr(to)?);
    // SAFETY: both pointers are NUL-terminated strings that live for the
    // call. clonefile fails when `to` exists and leaves nothing on failure.
    check(unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), 0) }).map(|_| ())
}

/// `ENOTSUP` is a file system that is not APFS; `EXDEV` is a source on
/// another volume.
pub(crate) fn clone_unsupported(errno: i32) -> bool {
    matches!(errno, libc::ENOTSUP | libc::EXDEV)
}

pub(crate) fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    let (a, b) = (cstr(a)?, cstr(b)?);
    // SAFETY: both pointers are NUL-terminated strings that live for the call.
    check(unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) }).map(|_| ())
}

unsafe extern "C" {
    /// `unistd.h`: flush the volume that holds `fd`.
    fn fsync_volume_np(fd: libc::c_int, flags: libc::c_int) -> libc::c_int;
}

/// As `F_FULLFSYNC`: have the drive write out its cache too.
const SYNC_VOLUME_FULLSYNC: libc::c_int = 0x01;
/// Return once the writes are done. Plain `sync` only starts them.
const SYNC_VOLUME_WAIT: libc::c_int = 0x02;

pub(crate) fn sync_filesystem(file: BorrowedFd<'_>) -> io::Result<()> {
    loop {
        // SAFETY: a valid descriptor and flags the call defines.
        let flushed = check(unsafe {
            fsync_volume_np(file.as_raw_fd(), SYNC_VOLUME_FULLSYNC | SYNC_VOLUME_WAIT)
        });
        match flushed {
            Err(error) if error.raw_os_error() == Some(libc::EINTR) => continue,
            other => return other.map(|_| ()),
        }
    }
}
