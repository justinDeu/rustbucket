//! Linux process-group supervisor used by the `rustbucket` composition root.

#[cfg(target_os = "linux")]
mod linux {
    use crate::exec::{
        BoxRead, BoxWrite, ExecBackend, ExecError, ProcessControl, ProcessHandle, ProcessSpec,
        Signal, StdinSpec,
    };
    use async_trait::async_trait;
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io::{Error, ErrorKind, Read};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::PathBuf;
    use std::process::{ExitStatus, Stdio};
    use std::sync::{Arc, Mutex};
    use tokio::io::unix::AsyncFd;
    use tokio::sync::Notify;

    /// A local backend whose small, pre-runtime helper owns the target process
    /// group. The host supplies its own executable; library code never guesses
    /// which binary contains the helper.
    pub struct SupervisedLocalBackend {
        helper: PathBuf,
    }

    impl SupervisedLocalBackend {
        pub fn new(helper: impl Into<PathBuf>) -> Self {
            Self {
                helper: helper.into(),
            }
        }
    }

    struct Completion {
        target: Option<std::io::Result<ExitStatus>>,
        supervisor: Option<std::io::Result<ExitStatus>>,
        group_exhausted: bool,
    }

    struct Shared {
        pgid: u32,
        active: Mutex<bool>,
        completion: Mutex<Completion>,
        completion_changed: Notify,
    }

    impl Shared {
        fn completed_status(&self) -> Option<std::io::Result<ExitStatus>> {
            let completion = self.completion.lock().unwrap();
            match (&completion.target, &completion.supervisor) {
                (Some(Ok(status)), _) => Some(Ok(*status)),
                (Some(Err(_)), Some(Ok(status))) if status.signal().is_some() => Some(Ok(*status)),
                (Some(Err(target)), Some(Ok(_))) => Some(Err(Error::new(
                    target.kind(),
                    format!("target status unavailable after supervisor exit: {target}"),
                ))),
                (Some(Err(target)), Some(Err(supervisor))) => Some(Err(Error::new(
                    supervisor.kind(),
                    format!(
                        "process supervisor wait failed: {supervisor}; target status unavailable: {target}"
                    ),
                ))),
                _ => None,
            }
        }
    }

    struct Lease {
        _fd: OwnedFd,
    }

    struct SupervisedControl {
        shared: Arc<Shared>,
        _lease: Arc<Lease>,
    }

    impl ProcessControl for SupervisedControl {
        fn signal(&self, signal: Signal) {
            let active = self.shared.active.lock().unwrap();
            if !*active || self.shared.pgid <= 1 {
                return;
            }
            let signal = match signal {
                Signal::Term => libc::SIGTERM,
                Signal::Kill => libc::SIGKILL,
            };
            // The active lock is also held while the reaper retires this
            // identity, before it reaps the group anchor. A stale control can
            // therefore never signal a newly reused numeric process group.
            unsafe {
                libc::killpg(self.shared.pgid as libc::pid_t, signal);
            }
        }

        fn group_alive(&self) -> bool {
            let active = self.shared.active.lock().unwrap();
            if !*active
                || self.shared.pgid <= 1
                || self.shared.completion.lock().unwrap().group_exhausted
            {
                return false;
            }
            unsafe { libc::killpg(self.shared.pgid as libc::pid_t, 0) == 0 }
        }
    }

    struct SupervisedHandle {
        shared: Arc<Shared>,
        control: Arc<SupervisedControl>,
        stdin: Option<tokio::process::ChildStdin>,
        stdout: Option<tokio::process::ChildStdout>,
        stderr: Option<tokio::process::ChildStderr>,
    }

    impl Drop for SupervisedHandle {
        fn drop(&mut self) {
            self.control.signal(Signal::Kill);
        }
    }

    #[async_trait]
    impl ProcessHandle for SupervisedHandle {
        fn pid(&self) -> Option<u32> {
            Some(self.shared.pgid)
        }

        fn control(&self) -> Arc<dyn ProcessControl> {
            self.control.clone()
        }

        fn take_stdin(&mut self) -> Option<BoxWrite> {
            self.stdin.take().map(|pipe| Box::new(pipe) as BoxWrite)
        }

        fn take_stdout(&mut self) -> Option<BoxRead> {
            self.stdout.take().map(|pipe| Box::new(pipe) as BoxRead)
        }

        fn take_stderr(&mut self) -> Option<BoxRead> {
            self.stderr.take().map(|pipe| Box::new(pipe) as BoxRead)
        }

        async fn wait(&mut self) -> std::io::Result<ExitStatus> {
            loop {
                let changed = self.shared.completion_changed.notified();
                if let Some(status) = self.shared.completed_status() {
                    return status;
                }
                changed.await;
            }
        }

        fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
            self.shared.completed_status().transpose()
        }
    }

    fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(Error::last_os_error());
        }
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
        {
            Err(Error::last_os_error())
        } else {
            Ok(())
        }
    }

    async fn read_exact<const N: usize>(fd: OwnedFd) -> std::io::Result<[u8; N]> {
        set_nonblocking(fd.as_raw_fd())?;
        let fd = AsyncFd::new(fd)?;
        let mut bytes = [0u8; N];
        let mut offset = 0;
        while offset < N {
            let mut ready = fd.readable().await?;
            let read = unsafe {
                libc::read(
                    fd.as_raw_fd(),
                    bytes[offset..].as_mut_ptr().cast(),
                    N - offset,
                )
            };
            if read > 0 {
                offset += read as usize;
                continue;
            }
            if read == 0 {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "supervisor channel closed",
                ));
            }
            let error = Error::last_os_error();
            if error.kind() == ErrorKind::WouldBlock {
                ready.clear_ready();
                continue;
            }
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        Ok(bytes)
    }

    async fn read_i32(fd: OwnedFd) -> std::io::Result<i32> {
        read_exact(fd).await.map(i32::from_ne_bytes)
    }

    async fn read_target_status(fd: OwnedFd) -> std::io::Result<(ExitStatus, bool)> {
        let bytes = read_exact::<8>(fd).await?;
        let status = i32::from_ne_bytes(bytes[..4].try_into().unwrap());
        let group_exhausted = i32::from_ne_bytes(bytes[4..].try_into().unwrap()) != 0;
        Ok((ExitStatus::from_raw(status), group_exhausted))
    }

    fn store_target_status(shared: &Shared, status: std::io::Result<(ExitStatus, bool)>) {
        let mut completion = shared.completion.lock().unwrap();
        match status {
            Ok((status, group_exhausted)) => {
                completion.group_exhausted = group_exhausted;
                completion.target = Some(Ok(status));
            }
            Err(error) => completion.target = Some(Err(error)),
        }
        drop(completion);
        shared.completion_changed.notify_one();
    }

    fn store_supervisor_status(shared: &Shared, status: std::io::Result<ExitStatus>) {
        shared.completion.lock().unwrap().supervisor = Some(status);
        shared.completion_changed.notify_one();
    }

    #[async_trait]
    impl ExecBackend for SupervisedLocalBackend {
        async fn spawn(&self, spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, ExecError> {
            let (lease_read, lease_write) = pipe().map_err(|source| ExecError::Spawn {
                program: spec.program.clone(),
                source,
            })?;
            let (setup_read, setup_write) = pipe().map_err(|source| ExecError::Spawn {
                program: spec.program.clone(),
                source,
            })?;
            let (status_read, status_write) = pipe().map_err(|source| ExecError::Spawn {
                program: spec.program.clone(),
                source,
            })?;
            let inherited = [
                lease_read.as_raw_fd(),
                setup_write.as_raw_fd(),
                status_write.as_raw_fd(),
            ];

            let mut command = std::process::Command::new(&self.helper);
            command
                .arg("exec-supervisor")
                .arg(lease_read.as_raw_fd().to_string())
                .arg(setup_write.as_raw_fd().to_string())
                .arg(status_write.as_raw_fd().to_string())
                .arg(&spec.program)
                .args(&spec.args)
                .current_dir(&spec.cwd)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0);
            command.stdin(match &spec.stdin {
                StdinSpec::Null => Stdio::null(),
                StdinSpec::Piped | StdinSpec::Bytes(_) => Stdio::piped(),
            });
            for name in &spec.env.remove {
                command.env_remove(name);
            }
            command.envs(&spec.env.set);
            // Only the helper child receives these descriptors. Clearing
            // CLOEXEC in the multithreaded daemon would let an unrelated
            // concurrent spawn inherit and retain its lease or channels.
            unsafe {
                command.pre_exec(move || {
                    for fd in inherited {
                        if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                            return Err(Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }

            let mut child = tokio::process::Command::from(command)
                .spawn()
                .map_err(|source| ExecError::Spawn {
                    program: spec.program.clone(),
                    source,
                })?;
            let pgid = child.id().ok_or_else(|| {
                ExecError::Process("the process supervisor has no process id".to_string())
            })?;
            drop((lease_read, setup_write, status_write));

            let setup_result =
                tokio::time::timeout(std::time::Duration::from_secs(5), read_i32(setup_read)).await;
            let errno = match setup_result {
                Ok(Ok(errno)) => errno,
                Ok(Err(source)) => {
                    drop(lease_write);
                    unsafe { libc::killpg(pgid as libc::pid_t, libc::SIGKILL) };
                    let _ = child.wait().await;
                    return Err(ExecError::Spawn {
                        program: spec.program.clone(),
                        source,
                    });
                }
                Err(_) => {
                    drop(lease_write);
                    unsafe { libc::killpg(pgid as libc::pid_t, libc::SIGKILL) };
                    let _ = child.wait().await;
                    return Err(ExecError::Spawn {
                        program: spec.program.clone(),
                        source: Error::new(
                            std::io::ErrorKind::TimedOut,
                            "process supervisor setup timed out",
                        ),
                    });
                }
            };
            if errno != 0 {
                // The helper has already killed/reaped anything it managed to
                // start. Report the target, not the hidden helper, as failed.
                let _ = child.wait().await;
                return Err(ExecError::Spawn {
                    program: spec.program,
                    source: Error::from_raw_os_error(errno),
                });
            }

            let shared = Arc::new(Shared {
                pgid,
                active: Mutex::new(true),
                completion: Mutex::new(Completion {
                    target: None,
                    supervisor: None,
                    group_exhausted: false,
                }),
                completion_changed: Notify::new(),
            });
            let control = Arc::new(SupervisedControl {
                shared: shared.clone(),
                _lease: Arc::new(Lease { _fd: lease_write }),
            });
            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let status_shared = shared.clone();
            tokio::spawn(async move {
                store_target_status(&status_shared, read_target_status(status_read).await);
            });

            let reap_shared = shared.clone();
            tokio::spawn(async move {
                let waitid = loop {
                    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
                    let result = unsafe {
                        libc::waitid(
                            libc::P_PID,
                            pgid as libc::id_t,
                            info.as_mut_ptr(),
                            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                        )
                    };
                    if result != 0 {
                        break Err(Error::last_os_error());
                    }
                    if unsafe { info.assume_init().si_pid() } != 0 {
                        break Ok(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                };
                // Keep the anchor waitable until signalling is disabled. The
                // numeric PGID cannot be reused before this point.
                *reap_shared.active.lock().unwrap() = false;
                let _ = waitid;
                let result = child.wait().await;
                store_supervisor_status(&reap_shared, result);
            });

            Ok(Box::new(SupervisedHandle {
                shared,
                control,
                stdin,
                stdout,
                stderr,
            }))
        }
    }

    fn set_cloexec(fd: RawFd) -> std::io::Result<()> {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            Err(Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn write_i32(fd: RawFd, value: i32) {
        let bytes = value.to_ne_bytes();
        let _ = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    }

    fn write_target_status(fd: RawFd, status: i32, group_exhausted: bool) {
        let mut bytes = [0u8; 8];
        bytes[..4].copy_from_slice(&status.to_ne_bytes());
        bytes[4..].copy_from_slice(&i32::from(group_exhausted).to_ne_bytes());
        let _ = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    }

    fn lease_dead(fd: RawFd) -> bool {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN | libc::POLLHUP,
            revents: 0,
        };
        (unsafe { libc::poll(&mut pollfd, 1, 0) }) >= 0 && pollfd.revents & libc::POLLHUP != 0
    }

    fn kill_own_group() -> ! {
        unsafe { libc::killpg(libc::getpgrp(), libc::SIGKILL) };
        unsafe { libc::_exit(127) }
    }

    /// Run by the hidden CLI command before any runtime threads exist.
    pub fn run_supervisor(
        lease_fd: RawFd,
        setup_fd: RawFd,
        status_fd: RawFd,
        program: &OsStr,
        args: &[OsString],
    ) -> anyhow::Result<()> {
        if unsafe { libc::getpgrp() } != unsafe { libc::getpid() } {
            anyhow::bail!("process supervisor must own its process group");
        }
        for fd in [lease_fd, setup_fd, status_fd] {
            set_cloexec(fd)?;
        }
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) } != 0 {
            write_i32(
                setup_fd,
                Error::last_os_error().raw_os_error().unwrap_or(libc::EIO),
            );
            anyhow::bail!(
                "cannot become a child subreaper: {}",
                Error::last_os_error()
            );
        }
        let (exec_read, exec_write) = pipe()?;
        if lease_dead(lease_fd) {
            kill_own_group();
        }
        let pid = unsafe { libc::fork() };
        if pid == -1 {
            let error = Error::last_os_error();
            write_i32(setup_fd, error.raw_os_error().unwrap_or(libc::EIO));
            anyhow::bail!("cannot fork target: {error}");
        }
        if pid == 0 {
            drop(exec_read);
            if lease_dead(lease_fd) {
                unsafe { libc::_exit(127) };
            }
            unsafe {
                libc::close(lease_fd);
                libc::close(setup_fd);
                libc::close(status_fd);
            }
            let error = std::process::Command::new(program).args(args).exec();
            write_i32(
                exec_write.as_raw_fd(),
                error.raw_os_error().unwrap_or(libc::EIO),
            );
            unsafe { libc::_exit(127) };
        }
        drop(exec_write);
        // Ignore a graceful group stop in the supervisor only. The target was
        // forked before this disposition changed, so it keeps the disposition
        // the daemon intended; SIGKILL can still stop the entire group.
        if unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) } == libc::SIG_ERR {
            let error = Error::last_os_error();
            write_i32(setup_fd, error.raw_os_error().unwrap_or(libc::EIO));
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            anyhow::bail!("cannot ignore SIGTERM in process supervisor: {error}");
        }
        let exec_read = File::from(exec_read);
        let mut watched = [
            libc::pollfd {
                fd: lease_fd,
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
            libc::pollfd {
                fd: exec_read.as_raw_fd(),
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
        ];
        loop {
            if unsafe { libc::poll(watched.as_mut_ptr(), watched.len() as _, -1) } == -1 {
                if Error::last_os_error().kind() == ErrorKind::Interrupted {
                    continue;
                }
                kill_own_group();
            }
            if watched[0].revents & libc::POLLHUP != 0 {
                kill_own_group();
            }
            if watched[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                break;
            }
        }
        let mut exec_error = [0u8; 4];
        let read = loop {
            match (&exec_read).read(&mut exec_error) {
                Ok(read) => break read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => kill_own_group(),
            }
        };
        if read != 0 {
            let errno = if read == 4 {
                i32::from_ne_bytes(exec_error)
            } else {
                libc::EIO
            };
            write_i32(setup_fd, errno);
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
            return Ok(());
        }
        write_i32(setup_fd, 0);
        unsafe { libc::close(setup_fd) };
        // The target inherited the original stdio. The supervisor must not keep
        // its copies open, or pipe-based MCP clients could wait forever for EOF.
        for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            unsafe { libc::close(fd) };
        }

        let mut target_status = None;
        let mut status_sent = false;
        loop {
            let mut pollfd = libc::pollfd {
                fd: lease_fd,
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            };
            unsafe { libc::poll(&mut pollfd, 1, 25) };
            if pollfd.revents & libc::POLLHUP != 0 {
                kill_own_group();
            }
            let mut no_children = false;
            loop {
                let mut status = 0;
                let reaped = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
                if reaped == 0 {
                    break;
                }
                if reaped == -1 {
                    no_children = Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
                    break;
                }
                if reaped == pid && target_status.is_none() {
                    target_status = Some(status);
                }
            }
            if let Some(status) = target_status
                && !status_sent
            {
                // Report the target and the result of the same reap pass in one
                // pipe message. The daemon cannot observe the target exit before
                // learning whether this group already has no descendants.
                write_target_status(status_fd, status, no_children);
                status_sent = true;
            }
            // As a subreaper, ECHILD is the authoritative exhaustion proof:
            // no descendant can race into the group after this point. A child
            // that deliberately escaped with setsid remains our child and can
            // therefore keep this bounded supervisor alive; such descendants
            // are outside the containment guarantee.
            if target_status.is_some() && no_children {
                break;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn completion(target: std::io::Result<ExitStatus>, supervisor: ExitStatus) -> Shared {
            Shared {
                pgid: 0,
                active: Mutex::new(false),
                completion: Mutex::new(Completion {
                    target: Some(target),
                    supervisor: Some(Ok(supervisor)),
                    group_exhausted: false,
                }),
                completion_changed: Notify::new(),
            }
        }

        #[test]
        fn a_normal_supervisor_exit_cannot_fabricate_a_successful_target_status() {
            let shared = completion(
                Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "missing target status",
                )),
                ExitStatus::from_raw(0),
            );
            assert!(shared.completed_status().unwrap().is_err());
        }

        #[test]
        fn a_reported_target_status_wins_over_the_supervisors_exit() {
            let shared = completion(Ok(ExitStatus::from_raw(23 << 8)), ExitStatus::from_raw(0));
            assert_eq!(shared.completed_status().unwrap().unwrap().code(), Some(23));
        }

        #[test]
        fn an_interrupted_status_channel_reports_the_group_kill_signal() {
            let shared = completion(
                Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "missing target status",
                )),
                ExitStatus::from_raw(libc::SIGKILL),
            );
            assert_eq!(
                shared.completed_status().unwrap().unwrap().signal(),
                Some(libc::SIGKILL)
            );
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{SupervisedLocalBackend, run_supervisor};
