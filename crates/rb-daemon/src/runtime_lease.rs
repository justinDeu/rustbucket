//! A lifetime lock, not a PID probe: startup and teardown must not race.
use anyhow::{Context, Result, bail};
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub struct RuntimeLease(File);

impl RuntimeLease {
    pub fn acquire(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .with_context(|| format!("open runtime lease {}", path.display()))?;
        // SAFETY: file owns a live descriptor; flock does not retain pointers.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            bail!("runtime is already leased: {}", path.display());
        }
        Ok(Self(file))
    }
}

impl Drop for RuntimeLease {
    fn drop(&mut self) {
        // Keep the lock file forever: unlinking a locked inode creates two locks.
        // SAFETY: self still owns this descriptor.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_until_drop_and_never_unlinked() {
        let dir = rb_testing::TestDir::new();
        let path = dir.join("runtime.lock");
        let lease = RuntimeLease::acquire(&path).unwrap();
        assert!(RuntimeLease::acquire(&path).is_err());
        drop(lease);
        assert!(path.exists());
        let _next = RuntimeLease::acquire(&path).unwrap();
    }
}
