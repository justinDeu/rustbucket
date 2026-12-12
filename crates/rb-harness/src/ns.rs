//! The harness's own filesystem: a user and mount namespace with a private
//! tmpfs over `/tmp`, capped in bytes and inodes. Everything the harness
//! writes (config, state, sessions, the workspace) and everything its tools
//! and shells write to `/tmp` lands there, and the kernel frees it when the
//! last process in the namespace exits, `kill -9` included.
//!
//! Mounting needs root in a user namespace, and tools behave differently as
//! root (git, ssh), so it takes two steps: a namespace that maps the user to
//! root mounts the tmpfs, then a nested one maps root back to the user's
//! own uid and gid. A pid namespace on top holds a small init, which
//! reaps the orphans it adopts, and the harness under it: when either
//! dies, the kernel kills every process the harness started, so none
//! keeps the tmpfs alive.
//!
//! [`enter`] must run before any thread exists: the kernel refuses a new
//! user namespace to a process with more than one.

use anyhow::{Context, Result, anyhow};
use std::ffi::CString;

/// The caps of the private `/tmp`.
#[derive(Clone, Debug)]
pub struct TmpCaps {
    /// As tmpfs takes it: `256m`, `1g`.
    pub size: String,
    pub inodes: u64,
}

impl Default for TmpCaps {
    fn default() -> Self {
        Self {
            size: "256m".into(),
            inodes: 100_000,
        }
    }
}

fn os_error(what: &str) -> anyhow::Error {
    anyhow!("{what}: {}", std::io::Error::last_os_error())
}

fn write(path: &str, text: &str) -> Result<()> {
    std::fs::write(path, text).with_context(|| format!("writing {path}"))
}

/// Map the process's own ids in the user namespace it just made:
/// `inside` there is `outside` in the parent.
fn map_ids(inside: (u32, u32), outside: (u32, u32)) -> Result<()> {
    // Without `deny` an unprivileged process may not write a gid map.
    write("/proc/self/setgroups", "deny")?;
    write(
        "/proc/self/uid_map",
        &format!("{} {} 1", inside.0, outside.0),
    )?;
    write(
        "/proc/self/gid_map",
        &format!("{} {} 1", inside.1, outside.1),
    )?;
    Ok(())
}

fn unshare(flags: libc::c_int, what: &str) -> Result<()> {
    // SAFETY: unshare takes no pointers; the caller is single-threaded.
    if unsafe { libc::unshare(flags) } != 0 {
        let error = std::io::Error::last_os_error();
        if flags & libc::CLONE_NEWUSER != 0
            && matches!(
                error.raw_os_error(),
                Some(libc::EPERM | libc::ENOSPC | libc::EINVAL)
            )
        {
            return Err(anyhow!(
                "rb-harness needs unprivileged user namespaces for its private /tmp, and this \
                 machine refuses them ({error}). Check `sysctl kernel.unprivileged_userns_clone` \
                 and `user.max_user_namespaces`. The harness does not fall back to the host's /tmp"
            ));
        }
        return Err(anyhow!("{what}: {error}"));
    }
    Ok(())
}

fn mount(
    source: &str,
    target: &str,
    fstype: Option<&str>,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> Result<()> {
    let source = CString::new(source)?;
    let target = CString::new(target)?;
    let fstype = fstype.map(CString::new).transpose()?;
    let data = data.map(CString::new).transpose()?;
    // SAFETY: every pointer is a live NUL-terminated string or null.
    let done = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            fstype.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            flags,
            data.as_ref()
                .map_or(std::ptr::null(), |s| s.as_ptr().cast()),
        )
    };
    if done != 0 {
        return Err(os_error(&format!("mounting {}", target.to_string_lossy())));
    }
    Ok(())
}

/// Enter the namespaces and mount the private `/tmp`. Returns in the child
/// that runs the harness, as pid 1 of its pid namespace. The parent stays
/// behind to pass signals on and to exit with the child's status: this
/// function never returns there.
pub fn enter(caps: &TmpCaps) -> Result<()> {
    anyhow::ensure!(
        caps.size
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '%'),
        "--tmp-size takes a size such as 256m"
    );
    // SAFETY: plain getters.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    unshare(
        libc::CLONE_NEWUSER | libc::CLONE_NEWNS,
        "a user and mount namespace",
    )?;
    map_ids((0, 0), (uid, gid))?;
    // Nothing mounted here reaches the host, and nothing the host mounts
    // later reaches here.
    mount("none", "/", None, libc::MS_REC | libc::MS_PRIVATE, None)?;
    mount(
        "tmpfs",
        "/tmp",
        Some("tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV,
        Some(&format!(
            "size={},nr_inodes={},mode=1777",
            caps.size, caps.inodes
        )),
    )?;
    // Back to the user's own ids, for the harness and what it starts.
    unshare(libc::CLONE_NEWUSER, "the nested user namespace")?;
    map_ids((uid, gid), (0, 0))?;
    unshare(libc::CLONE_NEWPID, "a pid namespace")?;
    init_child()
}

/// Start the pid namespace: its first process (pid 1) is a small init,
/// and the harness is that init's child. The caller's process stays
/// behind, passes INT, TERM and HUP on, and exits as the namespace did.
/// Returns only in the harness.
///
/// The harness is not pid 1 itself: pid 1 adopts every orphan in the
/// namespace, and reaping them all (`waitpid(-1)`) would take the exit
/// statuses of the children the harness waits for.
fn init_child() -> Result<()> {
    let signals = blocked_signals();
    let init = fork("the namespace's first process")?;
    if init != 0 {
        supervise(init, &signals);
    }
    // Pid 1: dies with the process that started it, which takes the
    // namespace and all in it along.
    die_with_parent();
    let harness = fork("the harness")?;
    if harness != 0 {
        supervise(harness, &signals);
    }
    die_with_parent();
    // SAFETY: the set is the one blocked above.
    unsafe { libc::sigprocmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut()) };
    Ok(())
}

/// Block INT, TERM, HUP and CHLD, for [`supervise`] to take with
/// `sigwait`. A child unblocks them.
fn blocked_signals() -> libc::sigset_t {
    // SAFETY: an empty set is valid to fill; the mask call takes a pointer
    // to it.
    unsafe {
        let mut signals: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGCHLD] {
            libc::sigaddset(&mut signals, signal);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        signals
    }
}

fn fork(what: &str) -> Result<libc::pid_t> {
    // SAFETY: the process has one thread: the child goes on with a copy.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(os_error(&format!("starting {what}")));
    }
    Ok(pid)
}

fn die_with_parent() {
    // SAFETY: sets this process's parent-death signal.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
}

/// Wait for `child`: pass INT, TERM and HUP on to it, reap every child that
/// ends (orphans the namespace's init adopted among them), and exit as
/// `child` did.
fn supervise(child: libc::pid_t, signals: &libc::sigset_t) -> ! {
    loop {
        let mut signal: libc::c_int = 0;
        // SAFETY: waits for one of the blocked signals.
        unsafe { libc::sigwait(signals, &mut signal) };
        if signal != libc::SIGCHLD {
            // SAFETY: a signal to the child.
            unsafe { libc::kill(child, signal) };
            continue;
        }
        loop {
            let mut status: libc::c_int = 0;
            // SAFETY: reaps any child that ended, without blocking.
            let reaped = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if reaped <= 0 {
                break;
            }
            if reaped == child {
                let code = if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else {
                    128 + libc::WTERMSIG(status)
                };
                std::process::exit(code);
            }
        }
    }
}
