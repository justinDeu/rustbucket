//! What Rustbucket asks of the operating system where the systems differ.
//!
//! Each public function asks a question that Linux and macOS answer by
//! different means: is that process running, what started it, tell me when
//! it exits, share this file's blocks. The answer comes from [`linux`] or
//! [`macos`], one file per system, and every other crate calls the function
//! and names no system. A port to a third system is one more such file.
//!
//! Rules for what goes here:
//!
//! - A function is named for the question, never for the mechanism
//!   (`process::state`, not a read of `/proc/<pid>/stat`).
//! - A function that may be unable to tell returns `io::Result`. "Could not
//!   tell" is never folded into `true` or `false` here: the caller decides
//!   what an unknown means for it, in sight of the reader.
//! - Where one system gives a weaker guarantee, the function's doc says so.
//! - Code that only one system can run at all (namespaces, the exec
//!   supervisor) is no question with two answers and stays where it is,
//!   behind its own `cfg`.
//!
//! Std and libc only, so every crate may link it.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("rb-sys answers for Linux and macOS only: add a module for this system");

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as imp;

pub mod fs;
pub mod mem;
pub mod process;

/// Bytes a Unix socket path may hold, counting the terminating NUL
/// (`sizeof(sockaddr_un.sun_path)`): 108 on Linux, 104 on macOS.
pub const SUN_PATH_MAX: usize = {
    // SAFETY: `sockaddr_un` is plain integers and a byte array, for which
    // all zeroes is a value.
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_path.len()
};

/// Set the calling thread's `errno`. `readdir` reports an error only
/// through it, so a caller clears it before the call to tell an error from
/// the end of the directory.
pub fn set_errno(value: i32) {
    imp::set_errno(value);
}

/// A libc return value of -1 as the error `errno` holds.
fn check(ret: libc::c_int) -> std::io::Result<libc::c_int> {
    if ret == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// A path as a C string. A NUL inside is no name a file system has.
fn cstr(path: &std::path::Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_socket_path_limit_is_the_address_field() {
        let expected = if cfg!(target_os = "linux") { 108 } else { 104 };
        assert_eq!(super::SUN_PATH_MAX, expected);
    }

    #[test]
    fn errno_is_set_for_this_thread() {
        super::set_errno(libc::EIO);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EIO)
        );
        super::set_errno(0);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(0));
    }
}
