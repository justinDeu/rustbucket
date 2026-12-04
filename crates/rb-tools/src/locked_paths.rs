//! Files this process holds a POSIX record lock on.
//!
//! A record lock belongs to the process, and the kernel drops every lock
//! the process holds on a file when the process closes *any* descriptor of
//! that file, not only the one the lock was taken through. So while a path
//! is held here, nothing else in this process may open it: a tool or a
//! script that reads the file for a moment would silently let the lock go.
//! The file tools refuse such a path, the search walks skip it, and so does
//! `rb.fs`.
//!
//! [`rb_agent::session::store::lock`] is the holder: the session's `lock`
//! path goes in when the lock is taken and comes out when it is dropped.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

fn held() -> &'static Mutex<HashSet<PathBuf>> {
    static HELD: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Say this process holds `path`, a canonical path, until [`release`] says
/// otherwise. Returns false when it is held already.
pub fn hold(path: &Path) -> bool {
    held().lock().unwrap().insert(path.to_path_buf())
}

/// Take `path` back out, when its lock is let go.
pub fn release(path: &Path) {
    held().lock().unwrap().remove(path);
}

/// Whether this process holds `path` locked, so opening the file would let
/// the lock go.
pub fn is_held(path: &Path) -> bool {
    held().lock().unwrap().contains(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_held_until_it_is_released() {
        let path = Path::new("/nonexistent-session/lock");
        assert!(hold(path), "taken");
        assert!(!hold(path), "already held");
        assert!(is_held(path));
        release(path);
        assert!(!is_held(path), "released");
    }
}
