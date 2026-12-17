//! A summary of every session, kept in the sessions directory so a listing
//! reads one small file and a `stat` per session instead of parsing every
//! transcript.
//!
//! The index is derived data. Each entry remembers the size and mtime of
//! the file it was built from. A listing compares that stamp with the file
//! on disk and rebuilds only the entries that differ, so a missing,
//! damaged or outdated index file costs time, never correctness.

use crate::session::SessionRecord;
use crate::session::text::{
    FIRST_PROMPT_MAX, derive_first_prompt, derive_preview, title_or_prompt,
};
use rb_schema::session::{SessionCheckout, SessionTitle};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// File name inside the sessions directory. The leading dot keeps it out
/// of the session listing.
pub const INDEX_FILE: &str = ".index.json";
const INDEX_VERSION: u32 = 3;

/// Size and modification time of the file an entry was built from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub len: u64,
    pub mtime_ns: u64,
}

impl Stamp {
    pub fn of(meta: &std::fs::Metadata) -> Self {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        Self {
            len: meta.len(),
            mtime_ns,
        }
    }
}

/// What a session list needs to know about one session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub id: String,
    /// The session's name, if someone gave it one.
    pub title: Option<SessionTitle>,
    /// The first user message on one line. What the list shows for a
    /// session with no title, and what a text filter searches.
    pub first_prompt: String,
    /// Start of the last assistant text, on one line. Empty before the
    /// assistant has said anything.
    pub preview: String,
    pub message_count: usize,
    pub created_at: u64,
    pub updated_at: u64,
    pub working_dir: Option<String>,
    pub provider_name: String,
    pub model_name: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    /// The session this one was forked from.
    #[serde(default)]
    pub forked_from: Option<String>,
    #[serde(default)]
    pub copied_turns: Option<usize>,
    /// The prompt now at the inherited boundary. Compare with the source's
    /// id before drawing an edge: either session can rewind past the split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_prompt: Option<String>,
    #[serde(default)]
    pub checkout: Option<SessionCheckout>,
    /// Whether the session's turn is parked on a call that waits for a
    /// daemon swap. `None` from an index written before the field: the
    /// record must be read to tell. Lets a daemon find the parked turns
    /// without loading every session.
    #[serde(default)]
    pub parked: Option<bool>,
    pub stamp: Stamp,
}

impl IndexEntry {
    /// Build the entry for `record`. `title` is the name the store holds for
    /// the session, when there is one.
    pub fn from_record(record: &SessionRecord, title: Option<&SessionTitle>, stamp: Stamp) -> Self {
        Self {
            id: record.id.clone(),
            title: title.cloned(),
            first_prompt: derive_first_prompt(&record.messages, FIRST_PROMPT_MAX)
                .unwrap_or_default(),
            preview: derive_preview(&record.messages),
            message_count: record.messages.len(),
            created_at: record.created_at,
            updated_at: record.updated_at,
            working_dir: record.working_dir.clone(),
            provider_name: record.provider_name.clone(),
            model_name: record.model_name.clone(),
            parent_id: record.parent_id.clone(),
            forked_from: record
                .lineage
                .as_ref()
                .map(|lineage| lineage.parent_session_id.clone()),
            copied_turns: record
                .lineage
                .as_ref()
                .and_then(|lineage| lineage.copied_turns),
            fork_prompt: record
                .lineage
                .as_ref()
                .and_then(|lineage| lineage.copied_turns)
                .and_then(|n| crate::session::rewind::turn_id(record, n))
                .map(str::to_owned),
            checkout: record.checkout.clone(),
            parked: Some(record.parked.is_some()),
            stamp,
        }
    }
}

impl IndexEntry {
    /// What to show for the session: its name, else the start of the first
    /// prompt, else a placeholder.
    pub fn display_title(&self) -> String {
        title_or_prompt(self.title.as_ref(), &self.first_prompt)
    }
}

/// What a listing keeps. Every part that is set must hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionFilter {
    /// The working directory the session ran in, trailing `/` ignored.
    pub directory: Option<String>,
    /// Words, all of which must appear in the title or the first prompt,
    /// in any order, ignoring case.
    pub text: Option<String>,
    /// Updated at or after this unix time.
    pub updated_from: Option<u64>,
    /// Updated at or before this unix time.
    pub updated_to: Option<u64>,
}

impl SessionFilter {
    pub fn matches(&self, entry: &IndexEntry) -> bool {
        if let Some(dir) = &self.directory {
            let same = entry
                .working_dir
                .as_deref()
                .is_some_and(|w| w.trim_end_matches('/') == dir.trim_end_matches('/'));
            if !same {
                return false;
            }
        }
        if self
            .updated_from
            .is_some_and(|from| entry.updated_at < from)
            || self.updated_to.is_some_and(|to| entry.updated_at > to)
        {
            return false;
        }
        match self.text.as_deref() {
            Some(text) if !text.trim().is_empty() => {
                let haystack = format!(
                    "{} {}",
                    entry.title.as_ref().map_or("", |t| t.text.as_str()),
                    entry.first_prompt
                )
                .to_lowercase();
                text.to_lowercase()
                    .split_whitespace()
                    .all(|word| haystack.contains(word))
            }
            _ => true,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct IndexFile {
    version: u32,
    entries: Vec<IndexEntry>,
}

/// Entries kept in memory by the store.
#[derive(Default)]
pub struct IndexCache {
    pub entries: HashMap<String, IndexEntry>,
    /// The index file has been merged in.
    pub file_read: bool,
    /// Entries changed since the file was last written.
    pub dirty: bool,
    /// Sessions whose file could not be read, with the file's stamp, so a
    /// listing does not read the same broken file again and again.
    pub unreadable: HashMap<String, Stamp>,
}

/// Read the index file. A missing or unreadable file is an empty index.
pub async fn read_file(sessions_dir: &Path) -> Vec<IndexEntry> {
    let Ok(bytes) = tokio::fs::read(sessions_dir.join(INDEX_FILE)).await else {
        return Vec::new();
    };
    match serde_json::from_slice::<IndexFile>(&bytes) {
        Ok(file) if file.version == INDEX_VERSION => file.entries,
        _ => Vec::new(),
    }
}

/// Write the index file through a temp file and a rename, so a reader never
/// sees half of it.
pub async fn write_file(sessions_dir: &Path, entries: Vec<IndexEntry>) -> std::io::Result<()> {
    let json = serde_json::to_vec(&IndexFile {
        version: INDEX_VERSION,
        entries,
    })
    .map_err(std::io::Error::other)?;
    // The pid keeps two processes (the daemon and a `sessions ls`) off each
    // other's temp file, the counter two listings in one process.
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let tmp = sessions_dir.join(format!(
        "{INDEX_FILE}.{}.{}.tmp",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    tokio::fs::write(&tmp, json).await?;
    tokio::fs::rename(&tmp, sessions_dir.join(INDEX_FILE)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::transcript::TranscriptMessage;

    fn entry(id: &str, dir: &str, first: &str, title: Option<SessionTitle>, at: u64) -> IndexEntry {
        let mut record = SessionRecord::new("p", "m", dir);
        record.id = id.to_string();
        record.updated_at = at;
        record.messages.push(TranscriptMessage::user_text(first));
        IndexEntry::from_record(&record, title.as_ref(), Stamp::default())
    }

    fn ids(entries: &[IndexEntry], filter: &SessionFilter) -> Vec<String> {
        entries
            .iter()
            .filter(|e| filter.matches(e))
            .map(|e| e.id.clone())
            .collect()
    }

    fn text(words: &str) -> SessionFilter {
        SessionFilter {
            text: Some(words.to_string()),
            ..SessionFilter::default()
        }
    }

    #[test]
    fn an_empty_filter_keeps_everything() {
        let all = [entry("a", "/w", "one", None, 1)];
        assert_eq!(ids(&all, &SessionFilter::default()), vec!["a"]);
        assert_eq!(ids(&all, &text("  ")), vec!["a"]);
    }

    #[test]
    fn text_matches_the_title_or_the_first_prompt_ignoring_case() {
        let all = [
            entry("a", "/w", "Fix the flaky test", None, 1),
            entry(
                "b",
                "/w",
                "something else",
                Some(SessionTitle::auto("Parser rewrite")),
                2,
            ),
            entry(
                "c",
                "/w",
                "unrelated",
                Some(SessionTitle::user("Release")),
                3,
            ),
        ];
        assert_eq!(ids(&all, &text("FLAKY")), vec!["a"]);
        assert_eq!(ids(&all, &text("parser")), vec!["b"]);
        assert_eq!(ids(&all, &text("release")), vec!["c"]);
        assert!(ids(&all, &text("nothing like it")).is_empty());
    }

    #[test]
    fn every_word_must_match_in_any_order() {
        let all = [
            entry("a", "/w", "Fix the flaky test", None, 1),
            entry("b", "/w", "Fix the parser", None, 2),
        ];
        assert_eq!(ids(&all, &text("test fix")), vec!["a"]);
        assert_eq!(ids(&all, &text("fix")), vec!["a", "b"]);
    }

    #[test]
    fn a_word_in_the_title_and_one_in_the_prompt_together_match() {
        let all = [entry(
            "a",
            "/w",
            "profile the startup",
            Some(SessionTitle::user("Perf work")),
            1,
        )];
        assert_eq!(ids(&all, &text("perf startup")), vec!["a"]);
    }

    #[test]
    fn the_updated_range_includes_both_ends() {
        let all = [
            entry("a", "/w", "x", None, 10),
            entry("b", "/w", "x", None, 20),
            entry("c", "/w", "x", None, 30),
        ];
        let range = |from, to| SessionFilter {
            updated_from: from,
            updated_to: to,
            ..SessionFilter::default()
        };
        assert_eq!(ids(&all, &range(Some(20), None)), vec!["b", "c"]);
        assert_eq!(ids(&all, &range(None, Some(20))), vec!["a", "b"]);
        assert_eq!(ids(&all, &range(Some(20), Some(20))), vec!["b"]);
        assert!(ids(&all, &range(Some(31), None)).is_empty());
    }

    #[test]
    fn the_directory_ignores_a_trailing_slash_and_the_parts_combine() {
        let all = [
            entry("a", "/w", "fix", None, 10),
            entry("b", "/x", "fix", None, 10),
        ];
        let filter = SessionFilter {
            directory: Some("/w/".to_string()),
            text: Some("fix".to_string()),
            updated_from: Some(5),
            updated_to: Some(15),
        };
        assert_eq!(ids(&all, &filter), vec!["a"]);
    }
}
