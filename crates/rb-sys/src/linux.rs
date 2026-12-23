//! Linux: `/proc`, pidfds and the Linux-only system calls.

use crate::process::State;
use crate::{check, cstr};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;

pub(crate) fn set_errno(value: i32) {
    // SAFETY: the location is per-thread and writable.
    unsafe { *libc::__errno_location() = value };
}

pub(crate) fn release_freed_heap() {
    #[cfg(target_env = "gnu")]
    // SAFETY: malloc_trim has no preconditions. It only returns free pages
    // and takes the arena locks it needs.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// `/proc/<pid>/stat` from the state field on. The line is
/// `pid (comm) S ...`, and the name may hold spaces and parentheses, so the
/// fields are counted from the last closing parenthesis.
fn stat_after_name(pid: libc::pid_t) -> io::Result<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let (_, fields) = stat.rsplit_once(')').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("/proc/{pid}/stat has no process name"),
        )
    })?;
    Ok(fields.to_owned())
}

/// Called for a pid that just took a signal. A missing entry is an error
/// here and never "gone": `/proc` may be absent, hide other processes, or
/// show another pid namespace. The caller signals again to tell.
pub(crate) fn state(pid: libc::pid_t) -> io::Result<State> {
    match stat_after_name(pid)?.trim_start().chars().next() {
        Some('Z') => Ok(State::Zombie),
        // Dead: past a zombie, about to leave the table.
        Some('X' | 'x') => Ok(State::Gone),
        Some(_) => Ok(State::Running),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("/proc/{pid}/stat has no state"),
        )),
    }
}

/// Whether the process table lists the pid, whatever a signal says of it.
/// An entry that cannot be looked at counts as there.
pub(crate) fn listed(pid: libc::pid_t) -> bool {
    Path::new(&format!("/proc/{pid}"))
        .try_exists()
        .unwrap_or(true)
}

/// The boot id and the start time in clock ticks since that boot (field 22
/// of `stat`, the twentieth from the state).
pub(crate) fn start_id(pid: libc::pid_t) -> io::Result<String> {
    let fields = stat_after_name(pid)?;
    let start = fields.split_whitespace().nth(19).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("/proc/{pid}/stat has no start time"),
        )
    })?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    Ok(format!("{}:{start}", boot.trim()))
}

/// The NUL-separated `NAME=value` block.
pub(crate) fn environ(pid: libc::pid_t) -> io::Result<Vec<u8>> {
    std::fs::read(format!("/proc/{pid}/environ"))
}

pub(crate) fn open_process(pid: libc::pid_t) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes a pid and flags and returns a new
    // descriptor, close-on-exec, or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call returned a fresh descriptor that this owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

pub(crate) fn signal_process(
    fd: BorrowedFd<'_>,
    _pid: libc::pid_t,
    signal: libc::c_int,
) -> io::Result<()> {
    // SAFETY: a valid pidfd, no siginfo, no flags.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn die_with_parent(command: &mut std::process::Command) -> bool {
    // SAFETY: the closure runs between fork and exec and calls only `prctl`,
    // which is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    true
}

pub(crate) fn close_on_exec_from(first: RawFd) -> io::Result<()> {
    // SAFETY: close_range takes two descriptor numbers and flags.
    let result = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            first as libc::c_uint,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The FICLONE ioctl: `ioctl(dest_fd, FICLONE, src_fd)` makes `dest` a
/// reflink of `src` on file systems that can (btrfs, xfs).
const FICLONE: libc::c_ulong = 0x4004_9409;

pub(crate) fn clone_file(from: &Path, to: &Path) -> io::Result<()> {
    let src = std::fs::File::open(from)?;
    let dest = std::fs::File::create_new(to)?;
    // SAFETY: the ioctl takes the source descriptor by value and touches
    // nothing of ours.
    if unsafe { libc::ioctl(dest.as_raw_fd(), FICLONE, src.as_raw_fd()) } != 0 {
        let error = io::Error::last_os_error();
        // The empty file this made is no clone. Best effort: a caller that
        // cannot have it there removes the tree it sits in.
        let _ = std::fs::remove_file(to);
        return Err(error);
    }
    Ok(())
}

/// `EINVAL` and `ENOTTY` are what a file system or kernel without the ioctl
/// answers; `EXDEV` is a source on another file system.
pub(crate) fn clone_unsupported(errno: i32) -> bool {
    matches!(
        errno,
        libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL | libc::EXDEV
    )
}

pub(crate) fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    let (a, b) = (cstr(a)?, cstr(b)?);
    // SAFETY: both pointers are NUL-terminated strings that live for the call.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn sync_filesystem(file: BorrowedFd<'_>) -> io::Result<()> {
    loop {
        // SAFETY: a valid descriptor.
        match check(unsafe { libc::syncfs(file.as_raw_fd()) }) {
            Err(error) if error.raw_os_error() == Some(libc::EINTR) => continue,
            other => return other.map(|_| ()),
        }
    }
}
