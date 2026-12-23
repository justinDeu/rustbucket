//! Questions about another process, asked by pid.
//!
//! A pid alone names whatever process holds the number now. [`Process`]
//! pins one: taken while the process is known to run, it keeps meaning
//! that process, so a wait or a signal through it never reaches a stranger
//! that got the number later.
//!
//! A pid is a number of one pid namespace. Every answer here is about the
//! namespace this process runs in: a pid another namespace wrote down (a
//! file shared with a sandbox) names an unrelated process here, or none.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

/// What a pid names right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// A process that runs (or sleeps, or is stopped).
    Running,
    /// A process that died and waits for its parent to collect it. It runs
    /// nothing and holds nothing, but its pid is still taken and a signal
    /// to it still "succeeds".
    Zombie,
    /// A process has the pid and this user may not signal it: it belongs
    /// to someone else. Whether it runs or is a zombie is not looked at.
    Foreign,
    /// No process has this pid.
    Gone,
}

/// The pid as the system takes it. 0 and anything past `i32::MAX` name no
/// process: as a `pid_t` they would mean "my process group" or "everyone".
fn raw(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0)
}

fn no_process(pid: u32) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("no process {pid}"))
}

/// What a signal that delivers nothing says of `pid`.
enum Probe {
    Mine,
    Foreign,
    Gone,
}

fn probe(pid: libc::pid_t) -> io::Result<Probe> {
    // SAFETY: signal 0 delivers nothing; it only checks the pid.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(Probe::Mine);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(Probe::Gone),
        Some(libc::EPERM) => Ok(Probe::Foreign),
        _ => Err(error),
    }
}

/// What `pid` names.
///
/// # Errors
///
/// A process of this user has the pid, and the system would not say
/// whether it runs or is a zombie: the process table could not be read (no
/// `/proc` on Linux, one that shows another pid namespace, one mounted to
/// hide processes). An error never means "gone".
pub fn state(pid: u32) -> io::Result<State> {
    let Some(pid) = raw(pid) else {
        return Ok(State::Gone);
    };
    match probe(pid)? {
        Probe::Gone => return Ok(State::Gone),
        Probe::Foreign => return Ok(State::Foreign),
        Probe::Mine => {}
    }
    match crate::imp::state(pid) {
        Ok(state) => Ok(state),
        // The table had nothing to say of a pid that just took a signal.
        // It exited meanwhile, or the table cannot be trusted: only a
        // second signal tells which.
        Err(error) => match probe(pid) {
            Ok(Probe::Gone) => Ok(State::Gone),
            _ => Err(error),
        },
    }
}

/// Whether `pid` is a running process of this user: the check for "is the
/// daemon (or the lock holder) I recorded still there". A zombie is not: a
/// daemon killed under the client that started it stays one for as long as
/// that client lives. Another user's process is not either: it only got the
/// number later. When the system cannot tell, the answer is `true`, so a
/// caller never takes over from a process that may still run.
pub fn is_live(pid: u32) -> bool {
    match state(pid) {
        Ok(state) => state == State::Running,
        Err(_) => true,
    }
}

/// Whether anything this process can see may hold `pid`: the check before
/// removing a file that a process left its pid on. Only a certain "free"
/// is `false`. A zombie, another user's process and a pid the system cannot
/// answer for all count as taken, and on Linux so does a pid that takes no
/// signal while the process table lists it: a `/proc` that shows another pid
/// namespace (a sandbox that shares files with its host). Leaving a dead
/// process's file is safer than taking a live one's.
pub fn pid_taken(pid: u32) -> bool {
    !matches!(state(pid), Ok(State::Gone)) || raw(pid).is_some_and(crate::imp::listed)
}

/// A string that differs between any two processes this machine has run,
/// the same pid at another time included: the boot it started in and its
/// start time. Record it beside a pid, and compare before trusting the pid
/// again.
pub fn start_id(pid: u32) -> io::Result<String> {
    crate::imp::start_id(raw(pid).ok_or_else(|| no_process(pid))?)
}

/// The environment `pid` was started with, for a process of this user. A
/// process can change its own variables later and those changes do not show
/// here; what it passes to a child it starts is that child's to report.
pub fn environ(pid: u32) -> io::Result<Vec<(OsString, OsString)>> {
    let block = crate::imp::environ(raw(pid).ok_or_else(|| no_process(pid))?)?;
    Ok(parse_environ(&block))
}

/// A NUL-separated block of `NAME=value` entries as pairs. An entry with no
/// name is not a variable and is dropped.
fn parse_environ(block: &[u8]) -> Vec<(OsString, OsString)> {
    use std::os::unix::ffi::OsStrExt;
    block
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let at = entry.iter().position(|byte| *byte == b'=')?;
            (at > 0).then(|| {
                (
                    std::ffi::OsStr::from_bytes(&entry[..at]).to_owned(),
                    std::ffi::OsStr::from_bytes(&entry[at + 1..]).to_owned(),
                )
            })
        })
        .collect()
}

/// One process, pinned: a pidfd on Linux, a kqueue that watches the pid on
/// macOS.
///
/// Its descriptor ([`AsFd`]) polls readable once the process has exited and
/// stays readable, on both systems, which is how an async runtime waits on
/// it without polling the clock.
#[derive(Debug)]
pub struct Process {
    pid: libc::pid_t,
    fd: OwnedFd,
}

impl Process {
    /// Pin the process that has `pid` now.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::NotFound`] when no process has the pid: it exited
    /// and was collected before the call. On macOS a zombie answers the
    /// same, since nothing of it is left to watch. Linux pins a zombie, and
    /// the handle reads as exited at once.
    pub fn open(pid: u32) -> io::Result<Self> {
        let raw = raw(pid).ok_or_else(|| no_process(pid))?;
        match crate::imp::open_process(raw) {
            Ok(fd) => Ok(Self { pid: raw, fd }),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Err(no_process(pid)),
            Err(error) => Err(error),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid as u32
    }

    /// Send `signal` to the process.
    ///
    /// On Linux the signal goes through the pidfd and can reach no other
    /// process. macOS has no such call: the signal goes to the pid after a
    /// check that the process has not exited. A pid is reused only after
    /// its parent collected the exit, so the window is the instant between
    /// that check and the signal.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::NotFound`] when the process is gone already.
    pub fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        match crate::imp::signal_process(self.fd.as_fd(), self.pid, signal) {
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Err(no_process(self.pid())),
            other => other,
        }
    }

    /// Whether the process has exited. Never blocks.
    ///
    /// "Exited" is the moment the system reports the exit. On macOS that
    /// can come an instant before the process shows as a zombie, so a
    /// [`state`] taken right after may still say running.
    ///
    /// # Errors
    ///
    /// The handle could not be asked. It says nothing about the process.
    pub fn has_exited(&self) -> io::Result<bool> {
        readable(self.fd.as_fd(), Duration::ZERO)
    }

    /// Block until the process exits, for at most `timeout`. Whether it
    /// exited.
    ///
    /// # Errors
    ///
    /// As [`Process::has_exited`].
    pub fn wait_exit(&self, timeout: Duration) -> io::Result<bool> {
        readable(self.fd.as_fd(), timeout)
    }
}

impl AsFd for Process {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl AsRawFd for Process {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// Whether `fd` polls readable within `timeout`. A signal that interrupts
/// the wait does not end it.
pub(crate) fn readable(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // Round up, so the last partial millisecond is waited out.
        let millis = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128);
        let mut poll = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, and the count says one.
        match unsafe { libc::poll(&mut poll, 1, millis as libc::c_int) } {
            0 if Instant::now() >= deadline => return Ok(false),
            0 => {}
            -1 => {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EINTR) {
                    return Err(error);
                }
            }
            _ => return Ok(true),
        }
    }
}

/// The environment out of a macOS `KERN_PROCARGS2` block: the argument
/// count, the program's path, NULs that pad it to a word, the arguments,
/// the environment, and then strings the kernel adds for the loader
/// (`executable_path=`, `ptr_munge=`), each NUL-terminated. The environment
/// ends at the first empty string. Compiled for tests everywhere, so the
/// parsing is checked on machines that are no Mac.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn environ_of_procargs(block: &[u8]) -> Option<&[u8]> {
    let (count, mut rest) = block.split_first_chunk::<4>()?;
    let count = i32::from_ne_bytes(*count);
    rest = &rest[rest.iter().position(|byte| *byte == 0)?..];
    rest = &rest[rest
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(rest.len())..];
    for _ in 0..count {
        rest = &rest[rest.iter().position(|byte| *byte == 0)? + 1..];
    }
    let mut end = 0;
    while end < rest.len() && rest[end] != 0 {
        end += rest[end..].iter().position(|byte| *byte == 0)? + 1;
    }
    Some(&rest[..end])
}

/// Have the system kill the process `command` starts when the thread that
/// starts it ends, so a daemon that dies takes its children along. Whether
/// the system can: Linux does (`PR_SET_PDEATHSIG`), macOS has no such
/// request and the command is left as it was. A caller that must not leak
/// children there needs another means (a supervisor that watches a pipe).
///
/// The signal follows the thread that spawned the command, not the process.
pub fn die_with_parent(command: &mut std::process::Command) -> bool {
    crate::imp::die_with_parent(command)
}

/// Mark every descriptor above standard error close-on-exec, so the program
/// this process is about to exec inherits none of them. For a
/// `Command::pre_exec` hook: it makes system calls only and allocates
/// nothing. macOS has no call for the whole range and marks each number up
/// to the process's current limit on open files, so a descriptor opened
/// under a higher limit that was since lowered is missed there.
pub fn close_inherited_on_exec() -> io::Result<()> {
    crate::imp::close_on_exec_from(3)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    /// Turns a hang into a failure. No assertion depends on how long
    /// anything took.
    const HANG_LIMIT: Duration = Duration::from_secs(60);

    /// A child that runs until its stdin closes or a signal ends it.
    fn idle_child() -> Child {
        Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn cat")
    }

    #[test]
    fn this_process_runs() {
        let me = std::process::id();
        assert_eq!(state(me).unwrap(), State::Running);
        assert!(is_live(me));
    }

    #[test]
    fn numbers_that_are_no_pid_name_no_process() {
        for pid in [0, u32::MAX, i32::MAX as u32 + 1] {
            assert_eq!(state(pid).unwrap(), State::Gone, "{pid}");
            assert!(!is_live(pid), "{pid}");
            assert!(!pid_taken(pid), "{pid}");
            assert_eq!(
                Process::open(pid).unwrap_err().kind(),
                io::ErrorKind::NotFound,
                "{pid}"
            );
            assert_eq!(
                start_id(pid).unwrap_err().kind(),
                io::ErrorKind::NotFound,
                "{pid}"
            );
            assert_eq!(
                environ(pid).unwrap_err().kind(),
                io::ErrorKind::NotFound,
                "{pid}"
            );
        }
    }

    #[test]
    fn a_killed_child_is_a_zombie_until_collected_and_then_gone() {
        let mut child = idle_child();
        let pid = child.id();
        let pinned = Process::open(pid).unwrap();
        assert_eq!(pinned.pid(), pid);
        assert_eq!(state(pid).unwrap(), State::Running);
        assert!(is_live(pid));
        assert!(pid_taken(pid));
        assert!(!pinned.has_exited().unwrap());

        pinned.signal(libc::SIGKILL).unwrap();
        assert!(
            pinned.wait_exit(HANG_LIMIT).unwrap(),
            "the child never exited"
        );
        assert!(pinned.has_exited().unwrap());
        assert_eq!(state(pid).unwrap(), State::Zombie);
        assert!(!is_live(pid), "a zombie is no live process");
        assert!(pid_taken(pid), "a zombie still has its pid");

        child.wait().unwrap();
        assert_eq!(state(pid).unwrap(), State::Gone);
        assert!(!is_live(pid));
        assert!(!pid_taken(pid));
        assert_eq!(
            pinned.signal(libc::SIGKILL).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            Process::open(pid).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn a_wait_on_a_running_process_times_out() {
        let mut child = idle_child();
        let pinned = Process::open(child.id()).unwrap();
        assert!(!pinned.wait_exit(Duration::ZERO).unwrap());
        assert!(!pinned.wait_exit(Duration::from_millis(1)).unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            pinned.has_exited().unwrap(),
            "the exit stays readable once collected"
        );
    }

    #[test]
    fn the_environment_is_what_the_process_was_started_with() {
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .env_clear()
            .env("RB_SYS_MARK", "a=b c")
            .env("RB_SYS_EMPTY", "")
            .spawn()
            .unwrap();
        let read = environ(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        let mut read = read.unwrap();
        read.sort();
        assert_eq!(
            read,
            [
                (OsString::from("RB_SYS_EMPTY"), OsString::new()),
                (OsString::from("RB_SYS_MARK"), OsString::from("a=b c")),
            ]
        );
    }

    #[test]
    fn an_environment_block_parses_into_pairs() {
        let parsed = parse_environ(b"A=1\0B=x=y\0\0=bad\0none\0C=\0");
        let expected = [("A", "1"), ("B", "x=y"), ("C", "")]
            .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        assert_eq!(parsed, expected);
    }

    #[test]
    fn the_start_id_names_one_process() {
        let me = std::process::id();
        let mine = start_id(me).unwrap();
        assert_eq!(mine, start_id(me).unwrap());

        let mut child = idle_child();
        let theirs = start_id(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        let theirs = theirs.unwrap();
        // One boot, so the part before the colon is shared.
        assert_eq!(
            mine.split_once(':').unwrap().0,
            theirs.split_once(':').unwrap().0
        );
        assert!(!mine.split_once(':').unwrap().1.is_empty());

        assert!(
            start_id(child.id()).is_err(),
            "a collected pid has no start"
        );
    }

    /// The write end of a pipe reaches the child only when nothing marked it
    /// close-on-exec. The read end sees end-of-file once every holder of
    /// the write end is gone, and the child is still running then.
    fn child_inherits_write_end(close_inherited: bool) -> bool {
        let (reader, writer) = io::pipe().unwrap();
        let fd = writer.as_raw_fd();
        let mut command = Command::new("cat");
        command.stdin(Stdio::piped()).stdout(Stdio::null());
        // SAFETY: the hook makes system calls only.
        unsafe {
            command.pre_exec(move || {
                // std opens pipes close-on-exec. Undo that in the child
                // alone, so no other test's child can inherit the pipe.
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if close_inherited {
                    close_inherited_on_exec()?;
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        drop(writer);
        let wait = if close_inherited {
            HANG_LIMIT
        } else {
            Duration::ZERO
        };
        let at_end = readable(reader.as_fd(), wait).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        !at_end
    }

    #[test]
    fn descriptors_marked_before_exec_do_not_reach_the_program() {
        assert!(child_inherits_write_end(false), "the control: it inherits");
        assert!(!child_inherits_write_end(true));
    }

    /// The request follows the thread that spawned the child, so a thread
    /// that ends stands in for a daemon that dies.
    #[test]
    fn a_child_told_to_die_with_its_parent_ends_when_its_spawner_does() {
        let (mut child, armed) = std::thread::spawn(|| {
            let mut command = Command::new("cat");
            command.stdin(Stdio::piped()).stdout(Stdio::null());
            let armed = die_with_parent(&mut command);
            (command.spawn().unwrap(), armed)
        })
        .join()
        .unwrap();
        assert_eq!(armed, cfg!(target_os = "linux"));
        let pinned = Process::open(child.id()).unwrap();
        if armed {
            assert!(
                pinned.wait_exit(HANG_LIMIT).unwrap(),
                "the child outlived the thread that spawned it"
            );
        } else {
            assert!(!pinned.has_exited().unwrap());
            child.kill().unwrap();
        }
        child.wait().unwrap();
    }

    #[test]
    fn the_environment_of_a_mac_process_ends_before_the_loaders_strings() {
        let block = |strings: &[u8]| {
            let mut block = 2i32.to_ne_bytes().to_vec();
            block.extend_from_slice(strings);
            block
        };
        let cases: [(&[u8], Option<&[u8]>); 6] = [
            (
                b"/bin/cat\0\0\0\0cat\0-u\0A=1\0B=\0\0\0executable_path=/bin/cat\0ptr_munge=\0",
                Some(b"A=1\0B=\0"),
            ),
            // Nothing after the environment.
            (b"/bin/cat\0cat\0-u\0A=1\0", Some(b"A=1\0")),
            // No environment at all.
            (
                b"/bin/cat\0cat\0-u\0\0executable_path=/bin/cat\0",
                Some(b""),
            ),
            (b"/bin/cat\0cat\0-u\0", Some(b"")),
            // Cut short: in the arguments, and in a variable.
            (b"/bin/cat\0cat", None),
            (b"/bin/cat\0cat\0-u\0A=1", None),
        ];
        for (strings, expected) in cases {
            assert_eq!(
                environ_of_procargs(&block(strings)),
                expected,
                "{:?}",
                String::from_utf8_lossy(strings)
            );
        }
        assert_eq!(environ_of_procargs(b"\x02\0"), None);
    }
}
