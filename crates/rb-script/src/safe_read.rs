//! Reading a file a project controls.
//!
//! A repository can ship a symbolic link to `/dev/zero` or to a FIFO, and git
//! stores it as is. Read before the user trusts anything, such a link would
//! grow the daemon until the box runs out of memory, or hang session open.

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// The bytes of the regular file at `path` (links followed), or `None` when
/// it is anything else, holds more than `limit` bytes, or cannot be read.
///
/// The type is checked on the open descriptor and the read is capped, so a
/// file swapped for a device after a `stat` still cannot be read past
/// `limit`. `O_NONBLOCK` keeps the open of a FIFO from waiting for a writer,
/// and `O_NOCTTY` keeps a terminal device from becoming ours.
pub fn read_regular(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// [`read_regular`] as text.
pub fn read_regular_text(path: &Path, limit: u64) -> Option<String> {
    String::from_utf8(read_regular(path, limit)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_regular_file_reads_up_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, "abcd").unwrap();
        assert_eq!(read_regular(&path, 4).as_deref(), Some(&b"abcd"[..]));
        assert_eq!(read_regular(&path, 3), None, "past the limit");
        assert_eq!(read_regular(&dir.path().join("gone"), 4), None);
    }

    // Regression: the trust hash read every project file whole, so a link to
    // /dev/zero in an untrusted clone grew the daemon without end.
    #[test]
    fn a_device_or_a_fifo_is_never_read() {
        let dir = tempfile::tempdir().unwrap();
        let zero = dir.path().join("zero");
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        assert_eq!(read_regular(&zero, 1 << 20), None);
        let fifo = dir.path().join("fifo");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(read_regular(&fifo, 1 << 20), None, "and it does not hang");
    }
}
