//! Pure helpers for transcript search.
//!
//! These functions depend on no client, so the match-finding and highlight
//! span-splitting logic can be unit-tested in isolation. The TUI calls
//! `find_search_matches` to decide which messages a query hits; its Lua
//! transcript renderer mirrors `split_text_matches` to split rendered spans
//! around matches (see `runtime/ui/lua/rb/ui/panels/transcript.lua`).

use rb_ipc::{ContentBlock, TranscriptMessage};

/// Flatten a message into the text a user is likely to search for: visible
/// body text, assistant thinking, tool names + inputs, and tool outputs. Used
/// by transcript search to decide which messages match a query.
pub fn collect_search_text(message: &TranscriptMessage) -> String {
    visible_search_text(message, &|_, _| true)
}

fn visible_search_text(
    message: &TranscriptMessage,
    include_thinking: &impl Fn(&str, usize) -> bool,
) -> String {
    let mut parts = Vec::new();
    for (i, block) in message.content.iter().enumerate() {
        if !matches!(block, ContentBlock::Thinking { .. }) || include_thinking(&message.id, i) {
            append_search_parts(block, &mut parts);
        }
    }
    parts.join("\n")
}

fn append_search_parts(block: &ContentBlock, parts: &mut Vec<String>) {
    match block {
        ContentBlock::Text { text } => parts.push(text.clone()),
        ContentBlock::Thinking { text, .. } => parts.push(text.clone()),
        ContentBlock::ToolUse { name, input, .. } => {
            parts.push(name.clone());
            parts.push(input.to_string());
        }
        ContentBlock::ToolResult { output, images, .. } => {
            parts.push(output.clone());
            parts.extend(images.iter().map(|image| image.label().to_string()));
        }
        ContentBlock::Image(image) => parts.push(image.label().to_string()),
        ContentBlock::FileMention { path, content, .. } => {
            parts.push(path.clone());
            parts.push(content.clone());
        }
        ContentBlock::ResourceMention {
            server,
            uri,
            content,
            ..
        } => {
            parts.push(format!("{server}:{uri}"));
            parts.push(content.clone());
        }
        ContentBlock::SkillInvocation {
            name, args, prompt, ..
        } => {
            parts.push(name.clone());
            parts.push(args.clone());
            parts.push(prompt.clone());
        }
        ContentBlock::MonitorNotice {
            command,
            last_output,
            ..
        }
        | ContentBlock::JobNotice {
            command,
            last_output,
            ..
        } => {
            parts.push(command.clone());
            if let Some(output) = last_output {
                parts.push(output.clone());
            }
        }
        ContentBlock::AgentNotice { agent, output, .. } => {
            parts.push(agent.clone());
            parts.push(output.clone());
        }
        ContentBlock::Compaction { summary, .. } => parts.push(summary.clone()),
        ContentBlock::Reminder { kind, text, .. } => {
            parts.push(kind.clone());
            parts.push(text.clone());
        }
        // A marker the transcript shows as a divider.
        ContentBlock::OutputsCleared { .. } | ContentBlock::CommandNotice { .. } => {}
        // A block a newer build wrote: this one cannot say what it shows.
        ContentBlock::Unknown(_) => {}
    }
}

/// Locate a zero-based occurrence of a single-line query within its message.
/// Only the selected message needs block coordinates for scrolling and folds.
/// The separators between parts cannot match a single-line query.
pub fn search_block(
    message: &TranscriptMessage,
    query: &str,
    mut occurrence: usize,
    include_thinking: impl Fn(&str, usize) -> bool,
) -> Option<(usize, usize)> {
    if query.is_empty() {
        return None;
    }
    let needle = query.to_lowercase();
    let mut parts = Vec::new();
    for (index, block) in message.content.iter().enumerate() {
        if matches!(block, ContentBlock::Thinking { .. }) && !include_thinking(&message.id, index) {
            continue;
        }
        parts.clear();
        append_search_parts(block, &mut parts);
        let hits: usize = parts
            .iter()
            .map(|s| s.to_lowercase().matches(&needle).count())
            .sum();
        if occurrence < hits {
            return Some((index, occurrence));
        }
        occurrence -= hits;
    }
    None
}

/// Return one message index per non-overlapping case-insensitive occurrence,
/// in transcript order. An empty query matches nothing.
pub fn find_search_matches(messages: &[TranscriptMessage], query: &str) -> Vec<usize> {
    extend_search_matches(messages, query, 0, &[])
}

/// The matches of `query` over `messages` when the first `kept` messages are
/// the ones `prior` was computed from: the entries of `prior` below `kept`
/// stay, and only `messages[kept..]` are searched. Equal to
/// `find_search_matches(messages, query)` when that premise holds.
pub fn extend_search_matches(
    messages: &[TranscriptMessage],
    query: &str,
    kept: usize,
    prior: &[usize],
) -> Vec<usize> {
    extend_visible_search_matches(messages, query, kept, prior, |_, _| true)
}

/// As `extend_search_matches`, with the caller deciding whether a thinking
/// block is searchable from its message id and zero-based block index.
pub fn extend_visible_search_matches(
    messages: &[TranscriptMessage],
    query: &str,
    kept: usize,
    prior: &[usize],
    include_thinking: impl Fn(&str, usize) -> bool,
) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    let kept = kept.min(messages.len());
    let needle = query.to_lowercase();
    let mut matches: Vec<usize> = prior.iter().copied().take_while(|&i| i < kept).collect();
    matches.extend(
        messages
            .iter()
            .enumerate()
            .skip(kept)
            .flat_map(|(i, message)| {
                let count = visible_search_text(message, &include_thinking)
                    .to_lowercase()
                    .matches(&needle)
                    .count();
                std::iter::repeat_n(i, count)
            }),
    );
    matches
}

/// Split `text` into segments around case-insensitive occurrences of `query`.
/// Each segment is `(text, is_match)`; concatenating the `text` of all segments
/// reconstructs the original. An empty query returns a single non-match segment
/// with the whole text. This is the pure helper behind the Lua-side highlight
/// pass; it is tested directly here.
///
/// Matching lowercases both sides char-by-char. The common case (ASCII and
/// most Latin/Cyrillic text) lowercases 1:1 by char. If a character in `text`
/// lowercases to a different number of chars (rare special-casing such as the
/// Turkish dotted capital I), the 1:1 index mapping would be unsafe, so we
/// fall back to a single non-highlighted segment rather than mis-slice.
pub fn split_text_matches(text: &str, query: &str) -> Vec<(String, bool)> {
    if query.is_empty() || text.is_empty() {
        return vec![(text.to_string(), false)];
    }
    let chars: Vec<char> = text.chars().collect();
    let lowered: String = text.to_lowercase();
    let needle_chars: Vec<char> = query.to_lowercase().chars().collect();
    // Guard against length-changing lowercasing (e.g. 'İ' -> 'i\u{0307}').
    if lowered.chars().count() != chars.len() {
        return vec![(text.to_string(), false)];
    }
    let lowered_chars: Vec<char> = lowered.chars().collect();
    let nlen = needle_chars.len();
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut last = 0usize;
    let mut i = 0usize;
    while i + nlen <= chars.len() {
        if lowered_chars[i..i + nlen] == needle_chars[..] {
            if i > last {
                let s: String = chars[last..i].iter().collect();
                out.push((s, false));
            }
            let s: String = chars[i..i + nlen].iter().collect();
            out.push((s, true));
            i += nlen;
            last = i;
        } else {
            i += 1;
        }
    }
    if last < chars.len() {
        let s: String = chars[last..].iter().collect();
        out.push((s, false));
    }
    if out.is_empty() {
        out.push((text.to_string(), false));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_ipc::{ContentBlock, Role, TranscriptMessage};

    fn msg(id: &str, role: Role, text: &str) -> TranscriptMessage {
        TranscriptMessage {
            id: id.into(),
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
            created_at: 0,
        }
    }

    #[test]
    fn find_search_matches_case_insensitive_substring() {
        let messages = vec![
            msg("1", Role::User, "Hello World"),
            msg("2", Role::Assistant, "nope"),
            msg("3", Role::User, "say hello again"),
            msg("4", Role::Assistant, "WORLD building"),
        ];
        assert_eq!(find_search_matches(&messages, "hello"), vec![0, 2]);
        assert_eq!(find_search_matches(&messages, "world"), vec![0, 3]);
        // Substring, not just whole words.
        assert_eq!(find_search_matches(&messages, "uild"), vec![3]);
    }

    #[test]
    fn occurrences_are_non_overlapping_and_resolve_to_their_own_block() {
        let mut m = msg("1", Role::Assistant, "AaAaA");
        m.content.push(ContentBlock::Text { text: "aA".into() });
        assert_eq!(
            find_search_matches(std::slice::from_ref(&m), "aa"),
            [0, 0, 0]
        );
        assert_eq!(search_block(&m, "AA", 1, |_, _| true), Some((0, 1)));
        assert_eq!(search_block(&m, "AA", 2, |_, _| true), Some((1, 0)));
        assert_eq!(search_block(&m, "AA", 3, |_, _| true), None);
    }

    #[test]
    fn extending_matches_equals_a_full_search() {
        let mut messages = vec![
            msg("1", Role::User, "Hello World"),
            msg("2", Role::Assistant, "nope"),
            msg("3", Role::User, "say hello again"),
        ];
        let prior = find_search_matches(&messages, "hello");
        messages.push(msg("4", Role::Assistant, "HELLO there"));
        messages.push(msg("5", Role::User, "other"));
        for kept in 0..=3 {
            assert_eq!(
                extend_search_matches(&messages, "hello", kept, &prior),
                find_search_matches(&messages, "hello"),
                "kept {kept}"
            );
        }
        // A shorter transcript drops matches past it.
        messages.truncate(1);
        assert_eq!(
            extend_search_matches(&messages, "hello", 1, &prior),
            vec![0]
        );
    }

    #[test]
    fn find_search_matches_empty_query_matches_nothing() {
        let messages = vec![msg("1", Role::User, "anything")];
        assert!(find_search_matches(&messages, "").is_empty());
    }

    #[test]
    fn find_search_matches_no_hits() {
        let messages = vec![msg("1", Role::User, "foo")];
        assert!(find_search_matches(&messages, "bar").is_empty());
    }

    #[test]
    fn find_search_matches_scans_tool_text() {
        let messages = vec![TranscriptMessage {
            id: "1".into(),
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "t1".into(),
                name: "read_file".into(),
                input: serde_json::json!({ "path": "/etc/hosts" }),
                preview: None,
            }],
            created_at: 0,
        }];
        assert_eq!(find_search_matches(&messages, "read_file"), vec![0]);
        assert_eq!(find_search_matches(&messages, "hosts"), vec![0]);
    }

    #[test]
    fn split_text_matches_marks_substrings() {
        let text = "Hello world, hello WORLD";
        let segs = split_text_matches(text, "hello");
        let matches: Vec<&str> = segs
            .iter()
            .filter(|(_, m)| *m)
            .map(|(s, _)| s.as_str())
            .collect();
        assert_eq!(matches, vec!["Hello", "hello"]);
        let gaps: Vec<&str> = segs
            .iter()
            .filter(|(_, m)| !*m)
            .map(|(s, _)| s.as_str())
            .collect();
        assert_eq!(gaps, vec![" world, ", " WORLD"]);
    }

    #[test]
    fn split_text_matches_empty_query_is_single_segment() {
        let segs = split_text_matches("anything", "");
        assert_eq!(segs, vec![("anything".to_string(), false)]);
    }

    #[test]
    fn split_text_matches_no_hits_returns_whole_text() {
        let segs = split_text_matches("foo bar", "baz");
        assert_eq!(segs, vec![("foo bar".to_string(), false)]);
    }

    #[test]
    fn split_text_matches_consecutive_matches() {
        // "aa" in "aaaa" -> two adjacent matches, no gap text between them.
        let segs = split_text_matches("aaaa", "aa");
        let rebuilt: String = segs.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(rebuilt, "aaaa");
        assert_eq!(segs.len(), 2);
        assert!(segs.iter().all(|(_, m)| *m));
    }

    #[test]
    fn split_text_matches_unicode_preserves_text() {
        // Non-ASCII text that lowercases 1:1 should still round-trip.
        let text = "Café Ümläuts";
        let segs = split_text_matches(text, "É");
        let rebuilt: String = segs.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(rebuilt, text);
        let matches: Vec<&str> = segs
            .iter()
            .filter(|(_, m)| *m)
            .map(|(s, _)| s.as_str())
            .collect();
        assert_eq!(matches, vec!["é"]);
    }
}
