//! A process the daemon waits on through a pidfd: no polling, and no PID
//! reuse, because the descriptor is taken while the process is known alive.

use anyhow::Result;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

pub(crate) struct PidWatch {
    fd: tokio::io::unix::AsyncFd<OwnedFd>,
}

impl PidWatch {
    pub(crate) fn open(pid: u32) -> Result<Self> {
        // SAFETY: pidfd_open takes a pid and flags and returns a new fd or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: the syscall returned a fresh descriptor this owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        debug_assert!(fd.as_raw_fd() >= 0);
        Ok(Self {
            fd: tokio::io::unix::AsyncFd::with_interest(fd, tokio::io::Interest::READABLE)?,
        })
    }

    /// Resolves once the process exited.
    pub(crate) async fn exited(&self) {
        // A pidfd polls readable when its process exits, and stays so.
        let _ = self.fd.readable().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The watch resolves when the process it names exits, and not before.
    #[tokio::test]
    async fn the_watch_ends_with_the_process() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep");
        let watch = PidWatch::open(child.id().expect("pid")).expect("pidfd");
        let exited = watch.exited();
        tokio::pin!(exited);
        tokio::select! {
            biased;
            () = exited.as_mut() => panic!("the process runs"),
            () = std::future::ready(()) => {}
        }
        child.start_kill().expect("kill");
        let _ = child.wait().await;
        tokio::time::timeout(rb_testing::HANG_LIMIT, exited)
            .await
            .expect("the watch saw the exit");
    }
}
