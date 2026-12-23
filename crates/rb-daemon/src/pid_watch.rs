//! A process the daemon waits on through a pinned handle
//! ([`rb_sys::process::Process`]): no polling, and no PID reuse, because
//! the handle is taken while the process is known alive.

use rb_sys::process::Process;
use std::io;

pub(crate) struct PidWatch {
    fd: tokio::io::unix::AsyncFd<Process>,
}

impl PidWatch {
    /// # Errors
    ///
    /// [`io::ErrorKind::NotFound`] when the process is gone already.
    pub(crate) fn open(pid: u32) -> io::Result<Self> {
        Ok(Self {
            fd: tokio::io::unix::AsyncFd::with_interest(
                Process::open(pid)?,
                tokio::io::Interest::READABLE,
            )?,
        })
    }

    /// Resolves once the process exited.
    pub(crate) async fn exited(&self) {
        // The handle polls readable when its process exits, and stays so.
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
        let watch = PidWatch::open(child.id().expect("pid")).expect("pinned");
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
