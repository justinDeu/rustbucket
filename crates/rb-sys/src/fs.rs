//! File operations the systems spell differently.

use std::io;
use std::os::fd::BorrowedFd;
use std::path::Path;

/// Make `to` a copy of the regular file `from` that shares its blocks, so
/// the copy is instant and takes no space until one side is written
/// (`FICLONE` on Linux, `clonefile` on macOS). `to` must not exist. A failure
/// removes what it made of `to`, as far as it can.
///
/// # Errors
///
/// [`clone_unsupported`] tells the failure that means "this file system
/// cannot share blocks" (ext4, tmpfs, a copy across file systems) from a
/// real one.
pub fn clone_file(from: &Path, to: &Path) -> io::Result<()> {
    crate::imp::clone_file(from, to)
}

/// Whether a [`clone_file`] error says the file system has no shared
/// blocks to give, which a caller treats as "copy nothing" and not as a
/// failure.
pub fn clone_unsupported(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(crate::imp::clone_unsupported)
}

/// Swap two paths in one step: a reader sees the old entry or the new one
/// at each path and nothing in between (`renameat2` with `RENAME_EXCHANGE`
/// on Linux, `renamex_np` with `RENAME_SWAP` on macOS). Both must exist,
/// on one file system.
pub fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    crate::imp::exchange(a, b)
}

/// Flush the file system that holds `file` to disk, and return once the
/// data is there (`syncfs` on Linux, `fsync_volume_np` on macOS, which also
/// has the drive empty its cache).
pub fn sync_filesystem(file: BorrowedFd<'_>) -> io::Result<()> {
    crate::imp::sync_filesystem(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_swaps_two_directories() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::write(a.join("from-a"), b"a").unwrap();
        std::fs::write(b.join("from-b"), b"b").unwrap();

        exchange(&a, &b).unwrap();

        assert!(a.join("from-b").is_file());
        assert!(b.join("from-a").is_file());
        assert!(!a.join("from-a").exists());
    }

    #[test]
    fn exchange_needs_both_paths() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        std::fs::create_dir(&a).unwrap();
        let error = exchange(&a, &dir.path().join("missing")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(a.is_dir());
    }

    /// Whether the temp file system can share blocks is the machine's
    /// business. Either answer has one right outcome, and both are checked.
    #[test]
    fn a_clone_is_whole_or_absent() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::write(&from, b"bytes").unwrap();
        match clone_file(&from, &to) {
            Ok(()) => assert_eq!(std::fs::read(&to).unwrap(), b"bytes"),
            Err(error) => {
                assert!(clone_unsupported(&error), "{error}");
                assert!(!to.exists(), "a failed clone left its target");
            }
        }
    }

    #[test]
    fn a_clone_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"kept").unwrap();
        let error = clone_file(&from, &to).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&to).unwrap(), b"kept");
    }

    #[test]
    fn a_missing_source_is_an_error_and_not_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let error = clone_file(&dir.path().join("none"), &dir.path().join("to")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!clone_unsupported(&error));
    }

    #[test]
    fn the_file_system_of_a_directory_is_flushed() {
        use std::os::fd::AsFd;
        let dir = tempfile::tempdir().unwrap();
        let handle = std::fs::File::open(dir.path()).unwrap();
        sync_filesystem(handle.as_fd()).unwrap();
    }
}
