//! The limits a helper process puts on itself before it reads input that
//! someone else made.
//!
//! A helper exists so that library code a hostile input can make slow or
//! large does not run in the daemon (the page converter, the image
//! converter). The helper's side calls [`lower`] before anything else in the
//! process starts: threads and a runtime count against the address space it
//! is about to limit. The daemon's side bounds the helper's wall time and
//! output on its own.

/// Set a resource's soft limit to `$soft` and its hard limit to `$hard`, or
/// to what the process already has when that is lower. A macro because the
/// type of the resource constants differs between C libraries.
macro_rules! lower_limit {
    ($resource:expr, $soft:expr, $hard:expr) => {{
        let mut current = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `current` is a valid, writable `rlimit`.
        if unsafe { libc::getrlimit($resource, &mut current) } != 0 {
            Err(std::io::Error::last_os_error())
        } else {
            let hard = ($hard as libc::rlim_t).min(current.rlim_max);
            let lowered = libc::rlimit {
                rlim_cur: ($soft as libc::rlim_t).min(hard).min(current.rlim_cur),
                rlim_max: hard,
            };
            // SAFETY: `lowered` is a valid `rlimit`.
            if unsafe { libc::setrlimit($resource, &lowered) } != 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }};
}

/// Lower the limits of this process, never raising one that is already
/// lower: no core dump, `cpu_seconds` of CPU time and `address_space` bytes
/// of address space.
pub fn lower(cpu_seconds: u64, address_space: u64) -> std::io::Result<()> {
    // A core dump of a process at its address space limit is as large as the
    // limit, for an input the helper was right to give up on.
    lower_limit!(libc::RLIMIT_CORE, 0, 0)?;
    // The soft limit sends SIGXCPU, which says why the helper died. The hard
    // limit a second later is the backstop for a process that handles it.
    lower_limit!(libc::RLIMIT_CPU, cpu_seconds, cpu_seconds + 1)?;
    lower_limit!(libc::RLIMIT_AS, address_space, address_space)?;
    Ok(())
}

/// How a helper called `what` that did not succeed ended, as a clause for
/// the note a tool shows: the limit it hit when the signal says so.
pub fn describe_exit(what: &str, status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.signal(), status.code()) {
        (Some(libc::SIGXCPU), _) => format!("the {what} ran out of CPU time"),
        // Rust aborts when an allocation fails, and the address space limit
        // is what makes one fail.
        (Some(libc::SIGABRT), _) => format!("the {what} ran out of memory"),
        (Some(libc::SIGKILL), _) => format!("the {what} was killed"),
        (Some(signal), _) => format!("the {what} died from signal {signal}"),
        (None, Some(code)) => format!("the {what} failed with exit status {code}"),
        (None, None) => format!("the {what} ended without a status"),
    }
}
