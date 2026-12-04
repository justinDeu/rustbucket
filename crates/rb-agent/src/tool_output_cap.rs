//! Caps oversized tool output before it enters the session transcript.
//!
//! Without this, a single tool call (e.g. a wide `grep`) can push
//! hundreds of KB into one turn; the next provider request then jumps by
//! that many tokens and can blow past the context window, bricking the
//! session with no way to recover. Truncating here — right after
//! `tool.run()` and before the transcript push, hooks, and IPC events —
//! means every downstream consumer only ever sees the capped form, and
//! the full output is still available on disk for the model to read
//! back with `read_file`.
//!
//! Spill files are grouped per session: the host names the session's own
//! directory for them (`RunTurnOptions::tool_output_dir`). The agent loop
//! hands that one directory to `read_file` as readable, so a session can
//! page through its own spilled output and nothing else outside its working
//! directory.

use std::path::Path;

/// Reduce an id to a single safe path component. Session ids come from
/// session files and tool-use ids from the provider, so neither may be
/// trusted to stay inside the directory it is joined onto.
pub(crate) fn path_component(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Empty, "." and ".." name the directory itself or its parent.
    if cleaned.chars().all(|c| c == '.') {
        format!("_{cleaned}")
    } else {
        cleaned
    }
}

/// Given raw tool output, return the text that should actually land in
/// the transcript: unchanged if it fits under `cap` chars, otherwise the
/// head and tail of the output around a note pointing at the full output
/// spilled to `<spill_dir>/<tool_use_id>.txt`. The tail is kept because
/// for build/test output the failure summary lives at the end — a
/// head-only cut discards exactly the lines the model needs (issue #100).
///
/// `cap == 0` disables the cap entirely (returns `output` unchanged) —
/// this is the knob's documented "off" value.
pub fn cap_tool_output(output: &str, cap: usize, spill_dir: &Path, tool_use_id: &str) -> String {
    if cap == 0 {
        return output.to_string();
    }
    let total_chars = output.chars().count();
    if total_chars <= cap {
        return output.to_string();
    }

    // Head gets ~2/3 of the budget (the command's framing and first
    // results), the tail the rest (summaries, error trailers).
    let head_budget = cap * 2 / 3;
    let tail_budget = cap - head_budget;
    let head = head_slice(output, head_budget);
    let tail = tail_slice(output, total_chars, tail_budget);

    let spill_path = spill_dir.join(format!("{}.txt", path_component(tool_use_id)));
    let save_note = match std::fs::create_dir_all(spill_dir)
        .and_then(|()| std::fs::write(&spill_path, output))
    {
        Ok(()) => format!(
            "full output saved to {}; read it with read_file using offset and limit",
            spill_path.display()
        ),
        Err(e) => {
            tracing::warn!(
                error = %e,
                path = %spill_path.display(),
                "failed to spill oversized tool output to disk"
            );
            "full output could not be saved to disk".to_string()
        }
    };

    format!(
        "{head}\n[tool output truncated: {} total, showing first {} and last {}; {save_note}]\n{tail}",
        format_size(output.len()),
        format_size(head.len()),
        format_size(tail.len()),
    )
}

/// The first `budget` chars of `s`, cut on a char boundary and, where one
/// exists within the cut, the last preceding newline — so the head
/// doesn't end mid-line.
fn head_slice(s: &str, budget: usize) -> &str {
    let byte_idx = match s.char_indices().nth(budget) {
        Some((idx, _)) => idx,
        None => s.len(),
    };
    let prefix = &s[..byte_idx];
    match prefix.rfind('\n') {
        Some(newline_idx) => &prefix[..newline_idx],
        None => prefix,
    }
}

/// The last `budget` chars of `s` (whose length is `total_chars`), cut on
/// a char boundary and advanced past the first newline within the cut —
/// so the tail starts at a line boundary rather than mid-line.
fn tail_slice(s: &str, total_chars: usize, budget: usize) -> &str {
    let byte_idx = match s.char_indices().nth(total_chars.saturating_sub(budget)) {
        Some((idx, _)) => idx,
        None => s.len(),
    };
    let suffix = &s[byte_idx..];
    match suffix.find('\n') {
        Some(newline_idx) => &suffix[newline_idx + 1..],
        None => suffix,
    }
}

/// Human-readable size, e.g. `748.4 KB` or `1.2 MB`. Tool output is
/// always at least KB-scale by the time this is called (callers only
/// invoke it once `len() > cap`, and `cap` defaults to 30_000), so
/// bytes/GB are not worth a dedicated branch.
fn format_size(bytes: usize) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let bytes = bytes as f64;
    if bytes >= MB {
        format!("{:.1} MB", bytes / MB)
    } else {
        format!("{:.1} KB", bytes / 1024.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_cap_returned_unchanged() {
        let out = tempfile::tempdir().unwrap();
        let result = cap_tool_output("short output", 1000, out.path(), "tid-1");
        assert_eq!(result, "short output");
        assert!(!out.path().join("tid-1.txt").exists());
    }

    #[test]
    fn zero_cap_disables_truncation() {
        let out = tempfile::tempdir().unwrap();
        let big = "x".repeat(500_000);
        let result = cap_tool_output(&big, 0, out.path(), "tid-2");
        assert_eq!(result, big);
        assert!(!out.path().join("tid-2.txt").exists());
    }

    #[test]
    fn over_cap_keeps_head_and_tail_and_spills_full_output() {
        let out = tempfile::tempdir().unwrap();
        // Numbered lines so head/tail provenance is checkable.
        let full: String = (0..1000).map(|i| format!("line-{i:04}\n")).collect();
        let cap = 300;

        let result = cap_tool_output(&full, cap, out.path(), "tid-3");

        // Head landed on a line boundary within its ~2/3 budget.
        let note_start = result
            .find("[tool output truncated:")
            .expect("note present");
        let head = result[..note_start].trim_end_matches('\n');
        assert!(head.chars().count() <= cap * 2 / 3);
        assert!(full.starts_with(head));
        assert!(head.starts_with("line-0000"));

        // Tail starts at a line boundary and ends where the output ends.
        let note_end = result[note_start..].find(']').expect("note closed") + note_start + 1;
        let tail = result[note_end..].trim_start_matches('\n');
        assert!(full.ends_with(tail));
        assert!(tail.starts_with("line-"));
        assert!(tail.contains("line-0999"));

        // Note carries the sizes and the spill path.
        let spill_path = out.path().join("tid-3.txt");
        assert!(result.contains(&spill_path.display().to_string()));
        assert!(result.contains("total, showing first"));
        assert!(result.contains("and last"));

        // Full content was written to disk, verbatim.
        let saved = std::fs::read_to_string(&spill_path).unwrap();
        assert_eq!(saved, full);
    }

    #[test]
    fn tail_survives_for_error_trailers() {
        // The motivating case: a long build log whose final lines carry
        // the failure summary must keep those lines in the transcript.
        let out = tempfile::tempdir().unwrap();
        let mut full = "noise\n".repeat(10_000);
        full.push_str("error[E0308]: mismatched types\ntest result: FAILED\n");

        let result = cap_tool_output(&full, 300, out.path(), "tid-6");

        assert!(result.contains("error[E0308]"));
        assert!(result.contains("test result: FAILED"));
    }

    #[test]
    fn unwritable_spill_dir_still_truncates() {
        // A spill "directory" that is actually a file: create_dir_all
        // fails, so the helper must fall back to "could not be saved"
        // but still return a truncated string.
        let out = tempfile::tempdir().unwrap();
        let blocked = out.path().join("blocked");
        std::fs::write(&blocked, "not a directory").unwrap();

        let big = "y".repeat(1000);
        let result = cap_tool_output(&big, 10, &blocked, "tid-4");

        assert!(result.contains("could not be saved"));
        assert!(result.len() < big.len());
    }

    #[test]
    fn spill_file_name_cannot_leave_the_spill_dir() {
        // The id comes from the provider. One carrying path separators must
        // not write outside the spill directory.
        let out = tempfile::tempdir().unwrap();
        let spill_dir = out.path().join("spill");
        let big = "z".repeat(1000);

        let result = cap_tool_output(&big, 10, &spill_dir, "../../escape/call:1");

        let expected = spill_dir.join(".._.._escape_call_1.txt");
        assert!(
            expected.exists(),
            "spill file must land inside the spill dir"
        );
        assert!(result.contains(&expected.display().to_string()));
        assert!(!out.path().join("escape").exists());
    }

    #[test]
    fn truncation_note_names_read_file() {
        let out = tempfile::tempdir().unwrap();
        let result = cap_tool_output(&"y".repeat(1000), 10, out.path(), "tid-7");
        assert!(result.contains("read_file"));
    }

    #[test]
    fn truncates_at_char_boundary_with_multibyte_input() {
        let out = tempfile::tempdir().unwrap();
        // Multi-byte chars straddling the naive byte cut point.
        let big = "é".repeat(50);
        let result = cap_tool_output(&big, 10, out.path(), "tid-5");
        // Must not panic on a non-boundary byte slice, and must be valid UTF-8.
        assert!(result.is_char_boundary(0));
        assert!(!result.is_empty());
    }
}
