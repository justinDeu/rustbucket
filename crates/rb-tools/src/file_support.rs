//! What the three file tools share: the `file_path` alias, the content hash
//! behind the read cache, and the diff the edit and write results carry.

use crate::limits::{DIFF_CONTEXT_LINES, MAX_DISPLAY_DIFF_BYTES, MAX_DISPLAY_DIFF_LINES};
use rb_schema::tool::{DiffKind, DiffLine, FileDiff, Hunk, LineKind};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use similar::{ChangeTag, TextDiff};
use std::fmt::Write as _;

/// Sentinel header that prefixes the diff text of a tool call's preview. The
/// TUI renderer keys off this exact marker to switch into the diff rendering
/// path, so keep it stable.
pub(crate) const DIFF_HEADER_MARKER: &str = "@@edit_file@@";

/// The file path of a call. Models trained on other harnesses name the
/// parameter `file_path`, and the tool accepts both.
pub(crate) fn path_arg(args: &Value) -> Option<&str> {
    args.get("path")
        .or_else(|| args.get("file_path"))
        .and_then(Value::as_str)
}

/// Rename `file_path` to `path` in a call's arguments, so the permission
/// layer, the preview and the transcript all see the one name the
/// descriptor declares.
pub(crate) fn normalize_path_alias(args: &mut Value) {
    let Some(map) = args.as_object_mut() else {
        return;
    };
    if !map.contains_key("path")
        && let Some(path) = map.remove("file_path")
    {
        map.insert("path".to_string(), path);
    }
}

/// The SHA-256 of file content, which the read cache keeps.
pub(crate) fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// What a file too big to hash is recorded with.
pub(crate) const NO_DIGEST: [u8; 32] = [0; 32];

/// The text of one line without its line ending.
fn line_text(raw: &str) -> String {
    let text = raw.strip_suffix('\n').unwrap_or(raw);
    text.strip_suffix('\r').unwrap_or(text).to_string()
}

/// The 1-based start of a range that begins at the 0-based `index` and spans
/// `lines`. An empty range starts at the index itself, the line it follows,
/// as in a unified diff.
fn range_start(index: usize, lines: usize) -> u32 {
    if lines == 0 {
        index as u32
    } else {
        index as u32 + 1
    }
}

/// The diff of a file that existed before and after.
pub(crate) fn diff_files(path: &str, before: &str, after: &str) -> FileDiff {
    let diff = TextDiff::from_lines(before, after);
    let mut hunks = Vec::new();
    for group in diff.grouped_ops(DIFF_CONTEXT_LINES) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        let (_, first_old, first_new) = first.as_tag_tuple();
        let (_, last_old, last_new) = last.as_tag_tuple();
        let mut lines = Vec::new();
        for op in &group {
            for change in diff.iter_changes(op) {
                let kind = match change.tag() {
                    ChangeTag::Equal => LineKind::Context,
                    ChangeTag::Delete => LineKind::Remove,
                    ChangeTag::Insert => LineKind::Add,
                };
                lines.push(DiffLine {
                    kind,
                    text: line_text(change.value()),
                });
            }
        }
        let old_lines = last_old.end - first_old.start;
        let new_lines = last_new.end - first_new.start;
        hunks.push(Hunk {
            old_start: range_start(first_old.start, old_lines),
            old_lines: old_lines as u32,
            new_start: range_start(first_new.start, new_lines),
            new_lines: new_lines as u32,
            lines,
        });
    }
    FileDiff {
        path: path.to_string(),
        kind: DiffKind::Modified,
        hunks,
    }
}

/// The diff of a file that did not exist: every line is an addition.
pub(crate) fn diff_created(path: &str, content: &str) -> FileDiff {
    let lines: Vec<DiffLine> = content
        .split_inclusive('\n')
        .map(|raw| DiffLine {
            kind: LineKind::Add,
            text: line_text(raw),
        })
        .collect();
    let hunks = if lines.is_empty() {
        Vec::new()
    } else {
        vec![Hunk {
            old_start: 0,
            old_lines: 0,
            new_start: 1,
            new_lines: lines.len() as u32,
            lines,
        }]
    };
    FileDiff {
        path: path.to_string(),
        kind: DiffKind::Created,
        hunks,
    }
}

/// The `display` payload for a result, or `None` when the diff is too long
/// to carry in the transcript, in rows or in bytes (one edit to a minified
/// bundle is two rows of megabytes). The summary in the result text still
/// counts every line.
pub(crate) fn display_payload(diff: &FileDiff) -> Option<Value> {
    let lines = || diff.hunks.iter().flat_map(|hunk| &hunk.lines);
    if lines().count() > MAX_DISPLAY_DIFF_LINES {
        return None;
    }
    if lines().map(|line| line.text.len()).sum::<usize>() > MAX_DISPLAY_DIFF_BYTES {
        return None;
    }
    Some(FileDiff::display(std::slice::from_ref(diff)))
}

/// The diff as the text a tool call's preview carries: the marker line, a
/// header with the path and the counts, then one `@` row per hunk and one
/// row per line, tagged `+`, `-` or a space, with a line number and a tab.
/// A deletion shows the old line number, the rest the new one.
pub(crate) fn marker_text(diff: &FileDiff) -> String {
    let (added, removed) = diff.counts();
    let mut out = String::new();
    let _ = writeln!(out, "{DIFF_HEADER_MARKER}");
    let _ = writeln!(out, "{} +{} -{}", diff.path, added, removed);
    for hunk in &diff.hunks {
        let _ = writeln!(
            out,
            "@ -{},{} +{},{}",
            hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
        );
        let mut old_no = hunk.old_start;
        let mut new_no = hunk.new_start;
        for line in &hunk.lines {
            let (tag, number) = match line.kind {
                LineKind::Context => {
                    new_no += 1;
                    old_no += 1;
                    (' ', new_no - 1)
                }
                LineKind::Remove => {
                    old_no += 1;
                    ('-', old_no - 1)
                }
                LineKind::Add => {
                    new_no += 1;
                    ('+', new_no - 1)
                }
            };
            let _ = writeln!(out, "{tag}{number}\t{}", line.text);
        }
    }
    if diff.hunks.is_empty() {
        out.push_str("(no textual change)\n");
    }
    // Drop the trailing newline so a caller's join does not leave a blank
    // tail line.
    out.pop();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn file_path_becomes_path_unless_path_is_there() {
        let mut args = json!({"file_path": "a.rs", "old_string": "x"});
        normalize_path_alias(&mut args);
        assert_eq!(args, json!({"path": "a.rs", "old_string": "x"}));

        let mut both = json!({"path": "a.rs", "file_path": "b.rs"});
        normalize_path_alias(&mut both);
        assert_eq!(both["path"], "a.rs");

        let mut not_an_object = json!("text");
        normalize_path_alias(&mut not_an_object);
        assert_eq!(not_an_object, json!("text"));
    }

    #[test]
    fn a_modified_file_has_hunks_with_one_based_ranges() {
        let before: String = (1..=20).map(|n| format!("line {n}\n")).collect();
        let after = before
            .replace("line 3\n", "line three\n")
            .replace("line 18\n", "line eighteen\n");
        let diff = diff_files("f.txt", &before, &after);
        assert_eq!(diff.kind, DiffKind::Modified);
        assert_eq!(diff.hunks.len(), 2);
        assert_eq!(diff.counts(), (2, 2));
        let first = &diff.hunks[0];
        assert_eq!((first.old_start, first.old_lines), (1, 6));
        assert_eq!((first.new_start, first.new_lines), (1, 6));
        let second = &diff.hunks[1];
        assert_eq!((second.old_start, second.old_lines), (15, 6));
        assert!(
            second
                .lines
                .iter()
                .any(|l| l.kind == LineKind::Add && l.text == "line eighteen")
        );
    }

    #[test]
    fn a_created_file_is_one_hunk_of_additions() {
        let diff = diff_created("new.txt", "a\r\nb\n");
        assert_eq!(diff.kind, DiffKind::Created);
        assert_eq!(diff.hunks.len(), 1);
        assert_eq!(diff.counts(), (2, 0));
        assert_eq!(diff.hunks[0].lines[0].text, "a");
        assert!(diff_created("empty.txt", "").hunks.is_empty());
    }

    #[test]
    fn marker_text_numbers_deletions_by_the_old_side() {
        let diff = diff_files("f.txt", "a\nb\nc\n", "a\nc\nd\n");
        let text = marker_text(&diff);
        assert!(text.starts_with("@@edit_file@@\nf.txt +1 -1\n@ -1,3 +1,3\n"));
        assert!(text.contains(" 1\ta\n-2\tb\n 2\tc\n+3\td"), "{text}");
    }

    #[test]
    fn a_diff_of_huge_lines_is_left_out_of_the_display() {
        let line = "x".repeat(MAX_DISPLAY_DIFF_BYTES);
        let diff = diff_files("min.js", &format!("{line}\n"), &format!("{line}y\n"));
        assert_eq!(diff.counts(), (1, 1));
        assert!(display_payload(&diff).is_none());
        let small = diff_files("s.js", "a\n", "b\n");
        assert!(display_payload(&small).is_some());
    }

    #[test]
    fn an_empty_side_starts_at_the_line_before_it() {
        let diff = diff_files("f.txt", "", "a\nb\n");
        let hunk = &diff.hunks[0];
        assert_eq!((hunk.old_start, hunk.old_lines), (0, 0));
        assert_eq!((hunk.new_start, hunk.new_lines), (1, 2));
        let emptied = diff_files("f.txt", "a\nb\n", "");
        let hunk = &emptied.hunks[0];
        assert_eq!((hunk.old_start, hunk.old_lines), (1, 2));
        assert_eq!((hunk.new_start, hunk.new_lines), (0, 0));
    }

    #[test]
    fn a_long_diff_is_left_out_of_the_display() {
        let content = "x\n".repeat(MAX_DISPLAY_DIFF_LINES + 1);
        assert!(display_payload(&diff_created("big.txt", &content)).is_none());
        let small = display_payload(&diff_created("s.txt", "x\n")).unwrap();
        assert_eq!(small["diff"][0]["path"], "s.txt");
    }
}
