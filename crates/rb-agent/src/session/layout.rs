//! Where a session lives on disk. `LAYOUT.md` beside this file is the list
//! of every name; this module is where the names are spelled.
//!
//! ```text
//! <data>/sessions/<workspace key>/<session id>/
//! ```

/// The append-only log, see [`crate::session::log`].
pub const LOG_FILE: &str = "log.jsonl";
/// The file a process holds a lock on while it writes the session.
pub const LOCK_FILE: &str = "lock";
/// The messages that wait for a turn: the session's input queue.
pub const QUEUE_FILE: &str = "queue.json";
/// Tool output too long for the transcript, one file per tool call, and the
/// background jobs' logs in `jobs/`.
pub const TOOL_OUTPUT_DIR: &str = "tool_outputs";
/// The directory the plan lives in. The file tools are opened onto this
/// directory so the model can write its plan, so it holds the plan and
/// nothing else: the log and the lock stay out of their reach.
pub const PLAN_DIR: &str = "plan";
/// The plan plan mode writes, in [`PLAN_DIR`].
pub const PLAN_FILE: &str = "plan.md";
/// Binary content a transcript refers to by hash: its images and their
/// originals, see [`crate::session::blobs`].
pub const BLOBS_DIR: &str = "blobs";
/// The session file of the format before the log, kept in the directory its
/// session was converted into.
pub const IMPORTED_FILE: &str = "imported.json";
/// The log the one-time move set aside when a flat log of the same session
/// turned up beside it (an older daemon still writing).
pub const SUPERSEDED_FILE: &str = "superseded.jsonl";
/// Present in a child's directory when the user stopped its last run through
/// a client. A model's message or `spawn` call does not resume such a child.
/// The next run clears it.
pub const STOPPED_BY_OWNER_FILE: &str = "stopped_by_owner";
/// The key of a session that has no working directory.
pub const NO_WORKSPACE_KEY: &str = "-";

/// Longest key, in bytes. File names stop at 255, and the session id and
/// the file names inside a session share the path.
const KEY_MAX: usize = 200;
/// Where a key too long to keep in full is cut.
const KEY_KEEP: usize = 160;

/// The name a directory has in the store: the canonical path, or `dir` as
/// given when it cannot be resolved (it is gone). A session stores its
/// working directory this way, so everything that compares one to a path a
/// client sent (`--cwd ../x`, a symlink) resolves the client's path first.
pub fn canonical_dir(dir: &str) -> String {
    std::fs::canonicalize(dir)
        .map_or_else(|_| dir.to_string(), |p| p.to_string_lossy().into_owned())
}

/// The directory name for the sessions that ran in `working_dir`, a
/// canonical path. The name is the path with every `/` as `_` and every
/// byte that is not a letter, digit, `.` or `-` as `%XX`, so a key is one
/// path component, never starts with `.` (the index file and temp files
/// do) and [`workspace_from_key`] gives the path back.
///
/// A path too long for a file name keeps its start and ends in `~` and a
/// hash of the whole path. Such a key cannot be turned back into the path.
/// The session's own header names it.
pub fn workspace_key(working_dir: Option<&str>) -> String {
    let Some(path) = working_dir.filter(|p| !p.is_empty()) else {
        return NO_WORKSPACE_KEY.to_string();
    };
    let mut key = String::with_capacity(path.len());
    for (at, byte) in path.bytes().enumerate() {
        match byte {
            b'/' => key.push('_'),
            b'.' if at == 0 => key.push_str("%2E"),
            b if b.is_ascii_alphanumeric() || b == b'.' || b == b'-' => key.push(b as char),
            b => key.push_str(&format!("%{b:02X}")),
        }
    }
    if key.len() <= KEY_MAX {
        return key;
    }
    // A key is ASCII. Cut between escapes, so the kept start still reads.
    let mut keep = KEY_KEEP;
    if let Some(at) = key[..keep].rfind('%')
        && at + 3 > keep
    {
        keep = at;
    }
    format!("{}~{:016x}", &key[..keep], fnv1a(path.as_bytes()))
}

/// The working directory a [`workspace_key`] stands for. `None` for the
/// no-workspace key, for a hashed key, and for anything this module did not
/// write.
pub fn workspace_from_key(key: &str) -> Option<String> {
    if key == NO_WORKSPACE_KEY || key.contains('~') {
        return None;
    }
    let bytes = key.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'_' => out.push(b'/'),
            b'%' => {
                let hex = key.get(at + 1..at + 3)?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                at += 2;
            }
            b => out.push(b),
        }
        at += 1;
    }
    String::from_utf8(out).ok()
}

/// A hash that is the same in every build, which `DefaultHasher` does not
/// promise.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Whether a directory entry name is a workspace key, as opposed to the
/// index file and its temp files.
pub fn is_key_name(name: &str) -> bool {
    !name.starts_with('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_the_path_with_slashes_as_underscores() {
        assert_eq!(
            workspace_key(Some("/home/user/src/rustbucket")),
            "_home_user_src_rustbucket"
        );
    }

    #[test]
    fn a_key_turns_back_into_its_path() {
        for path in [
            "/home/user/src/rustbucket",
            "/",
            "/a_b/c d/é/100%/.hidden/x.y-z",
            "/tmp/with\nnewline",
        ] {
            let key = workspace_key(Some(path));
            assert!(!key.contains('/'), "{key}");
            assert!(!key.starts_with('.'), "{key}");
            assert_eq!(workspace_from_key(&key).as_deref(), Some(path), "{key}");
        }
    }

    #[test]
    fn paths_that_differ_never_share_a_key() {
        // `_` is a byte of its own, so `/a_b` and `/a/b` stay apart.
        assert_ne!(workspace_key(Some("/a_b")), workspace_key(Some("/a/b")));
        assert_ne!(workspace_key(Some("/a%2Fb")), workspace_key(Some("/a/b")));
    }

    #[test]
    fn no_directory_has_its_own_key() {
        assert_eq!(workspace_key(None), NO_WORKSPACE_KEY);
        assert_eq!(workspace_key(Some("")), NO_WORKSPACE_KEY);
        assert_eq!(workspace_from_key(NO_WORKSPACE_KEY), None);
    }

    #[test]
    fn a_long_path_gets_a_short_key_that_still_tells_paths_apart() {
        let deep = format!("/{}", "segment/".repeat(60));
        let other = format!("{deep}other");
        let key = workspace_key(Some(&deep));
        assert!(key.len() <= KEY_MAX, "{}", key.len());
        assert!(key.starts_with("_segment_segment"));
        assert_ne!(key, workspace_key(Some(&other)));
        assert_eq!(key, workspace_key(Some(&deep)), "stable");
        assert_eq!(workspace_from_key(&key), None);
    }

    #[test]
    fn a_long_key_is_never_cut_inside_an_escape() {
        let path = format!("/{}", "é".repeat(100));
        let key = workspace_key(Some(&path));
        let kept = key.split('~').next().unwrap();
        // Every `%` in what was kept has its two digits.
        for (at, _) in kept.match_indices('%') {
            assert!(kept.len() >= at + 3, "{kept}");
        }
    }

    #[test]
    fn index_files_are_not_keys() {
        assert!(!is_key_name(".index.json"));
        assert!(is_key_name("_home_user"));
    }
}
