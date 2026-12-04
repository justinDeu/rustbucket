//! The files a Lua command attaches to the message it submits
//! (`ctx.submit(text, { mentions = { "src/lib.rs" } })`).
//!
//! The TUI reads the files of an `@` mention itself. A command runs in the
//! daemon, so the daemon reads them, and only inside the session's
//! workspace, as the file tools do.

use rb_schema::ipc::MentionPayload;
use rb_tools::scope::{self, ScopeRoots, WorkspaceRoot};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// The most of one file a mention carries, as an `@` mention.
const MAX_BYTES: u64 = 256 * 1024;

/// What the paths came to: a payload for each file that could be read, and
/// a line for each that could not.
pub struct Mentions {
    pub payloads: Vec<MentionPayload>,
    pub problems: Vec<String>,
}

/// Read `paths` as mentions of a session whose working directory is `cwd`
/// with the workspace `roots`. A path outside them, a file that is not a
/// regular text file and one that cannot be read go in `problems`.
pub fn read_mentions(cwd: &Path, roots: &[WorkspaceRoot], paths: &[String]) -> Mentions {
    let scope = ScopeRoots::new(cwd, roots, None);
    let mut out = Mentions {
        payloads: Vec::new(),
        problems: Vec::new(),
    };
    for raw in paths {
        let resolved = match scope::resolve_existing(raw, cwd, scope.read_roots()) {
            Ok(path) => path,
            Err(e) => {
                out.problems.push(format!("not attached, {raw}: {e}"));
                continue;
            }
        };
        match read_text(&resolved) {
            Ok((content, truncated, original_bytes)) => {
                out.payloads.push(MentionPayload {
                    path: raw.clone(),
                    line_count: content.lines().count(),
                    content,
                    truncated,
                    original_bytes,
                    server: None,
                });
            }
            Err(why) => out.problems.push(format!("not attached, {raw}: {why}")),
        }
    }
    out
}

/// The text of the regular file at `path`, cut to the last whole line that
/// fits `MAX_BYTES`, whether it was cut, and the file's size.
fn read_text(path: &Path) -> Result<(String, bool, u64), String> {
    // The same care as a project file: a FIFO must not block the open and a
    // device must not be read.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("it is not a regular file".to_string());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let cut = bytes.len() as u64 > MAX_BYTES;
    if cut {
        bytes.truncate(MAX_BYTES as usize);
        // Back to the last whole line, or the last whole character.
        match bytes.iter().rposition(|b| *b == b'\n') {
            Some(at) => bytes.truncate(at),
            None => {
                while !bytes.is_empty() && std::str::from_utf8(&bytes).is_err() {
                    bytes.pop();
                }
            }
        }
    }
    let text = String::from_utf8(bytes).map_err(|_| "it is not text".to_string())?;
    if text.contains('\0') {
        return Err("it is not text".to_string());
    }
    Ok((text, cut, meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_inside_the_workspace_are_read_and_others_are_reported() {
        let dir = rb_testing::TestDir::new();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.path().join("blob.bin"), b"ab\0cd").unwrap();
        let outside = rb_testing::TestDir::new();
        std::fs::write(outside.path().join("secret.txt"), "no").unwrap();
        let outside_path = outside.path().join("secret.txt").display().to_string();
        let got = read_mentions(
            dir.path(),
            &[],
            &[
                "a.txt".to_string(),
                "blob.bin".to_string(),
                outside_path,
                "missing.txt".to_string(),
            ],
        );
        assert_eq!(got.payloads.len(), 1);
        assert_eq!(got.payloads[0].path, "a.txt");
        assert_eq!(got.payloads[0].content, "one\ntwo\n");
        assert_eq!(got.payloads[0].line_count, 2);
        assert!(!got.payloads[0].truncated);
        assert_eq!(got.problems.len(), 3, "{:?}", got.problems);
        assert!(got.problems[0].contains("blob.bin") && got.problems[0].contains("not text"));
        assert!(got.problems[1].contains("outside the workspace"));
        assert!(got.problems[2].contains("missing.txt"));
    }

    #[test]
    fn a_big_file_is_cut_at_a_line_and_says_so() {
        let dir = rb_testing::TestDir::new();
        let line = "x".repeat(99) + "\n";
        std::fs::write(dir.path().join("big.txt"), line.repeat(4000)).unwrap();
        let got = read_mentions(dir.path(), &[], &["big.txt".to_string()]);
        let payload = &got.payloads[0];
        assert!(payload.truncated);
        assert_eq!(payload.original_bytes, 400_000);
        assert!(payload.content.len() as u64 <= MAX_BYTES);
        assert!(!payload.content.ends_with('\n'));
        assert!(payload.content.lines().all(|l| l.len() == 99));
    }
}
