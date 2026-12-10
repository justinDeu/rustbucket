//! `@` mentions: the files a message names.
//!
//! Typing `@` at the start of the input or after whitespace completes in the
//! input's own autocomplete popup (`runtime/mention_complete.rs`), from the
//! pieces here: the bounded walk of the working directory, the fuzzy
//! matching over its files, and path completion that steps one directory at a
//! time. On submit, `@path` mentions are read into the payloads the model
//! receives.

use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// File scanning
// ---------------------------------------------------------------------------

const MAX_RESULTS: usize = 200;

/// The most files the completion index holds. The walk stops there, so a
/// tree of millions of files costs a bounded index; the files past the bound
/// stay reachable by typing their directories.
pub const INDEX_LIMIT: usize = 50_000;

/// The most candidates one completion gives.
pub const MAX_CANDIDATES: usize = 100;

/// The most entries of one directory a path completion looks at.
const MAX_DIR_ENTRIES: usize = 20_000;

/// Maximum directory depth to descend during scanning. Bounds recursion
/// so a pathological tree (or, together with not-following symlinks, a
/// symlink loop) can't overflow the stack.
const MAX_SCAN_DEPTH: usize = 20;

/// Default byte cap for a single mentioned file before truncation.
/// Overridable per-run via `RUSTBUCKET_MENTION_MAX_BYTES`.
const DEFAULT_MENTION_MAX_BYTES: u64 = 262144; // 256 KiB

/// Resolve the per-file byte cap for mentions, honoring the
/// `RUSTBUCKET_MENTION_MAX_BYTES` env var (a non-zero positive integer);
/// falls back to [`DEFAULT_MENTION_MAX_BYTES`] when unset/invalid/zero.
pub fn mention_max_bytes() -> u64 {
    std::env::var("RUSTBUCKET_MENTION_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MENTION_MAX_BYTES)
}

/// Outcome of reading a mentioned file for attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MentionRead {
    /// File read successfully (possibly truncated to the byte cap).
    Ok {
        content: String,
        line_count: usize,
        truncated: bool,
        original_bytes: u64,
    },
    /// The file does not exist or could not be statted.
    NotFound,
    /// The file is binary (contains a NUL byte) and cannot be attached.
    Binary,
    /// Some other read error.
    ReadError(String),
}

/// Where a mentioned path points: `~/` is the home directory, an absolute
/// path is itself, and any other is relative to `working_dir`.
pub fn resolve_path(path: &str, working_dir: &Path) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    expand_home(path, home.as_deref()).unwrap_or_else(|| working_dir.join(path))
}

/// `~` and `~/rest` under `home`. `None` for any other path, and for a `~`
/// with no home to name.
pub fn expand_home(path: &str, home: Option<&Path>) -> Option<PathBuf> {
    if path == "~" {
        return home.map(Path::to_path_buf);
    }
    let rest = path.strip_prefix("~/")?;
    home.map(|home| home.join(rest))
}

/// Read a mentioned file (relative to `working_dir`), truncating to the
/// last complete line under `max_bytes`. Returns content + line count +
/// whether it was truncated + the original byte size. Detects not-found
/// and binary (`\0`) files.
pub fn read_mention(path: &str, working_dir: &Path, max_bytes: u64) -> MentionRead {
    let full_path = resolve_path(path, working_dir);
    let meta = match std::fs::metadata(&full_path) {
        Ok(m) => m,
        Err(_) => return MentionRead::NotFound,
    };
    let original_bytes = meta.len();

    let raw = match std::fs::read_to_string(&full_path) {
        Ok(c) => c,
        Err(e) => {
            // `read_to_string` rejects invalid UTF-8 (binary) with
            // InvalidData; treat that as a binary file.
            if e.kind() == std::io::ErrorKind::InvalidData {
                return MentionRead::Binary;
            }
            return MentionRead::ReadError(e.to_string());
        }
    };

    if raw.contains('\0') {
        return MentionRead::Binary;
    }

    let (content, truncated) = truncate_to_line_boundary(&raw, max_bytes);
    let line_count = content.lines().count();
    MentionRead::Ok {
        content,
        line_count,
        truncated,
        original_bytes,
    }
}

/// Truncate `text` to the last complete line whose end falls within
/// `max_bytes`. Returns the (possibly trimmed) text and whether it was
/// truncated. A file already within the cap is returned unchanged.
fn truncate_to_line_boundary(text: &str, max_bytes: u64) -> (String, bool) {
    if (text.len() as u64) <= max_bytes {
        return (text.to_string(), false);
    }
    let cap = max_bytes as usize;
    // Find the last newline at or before the cap so we cut on a line
    // boundary. If the first line alone exceeds the cap, fall back to a
    // UTF-8-safe byte cut.
    let head = &text[..cap.min(text.len())];
    let cut = match head.rfind('\n') {
        Some(idx) => idx, // exclude the trailing newline
        None => {
            // No newline within the cap: cut at the last char boundary <= cap.
            let mut end = cap.min(text.len());
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            end
        }
    };
    (text[..cut].to_string(), true)
}

/// Scan a directory for files, respecting `.gitignore` and common
/// exclusions. Returns relative paths sorted lexically, at most
/// [`MAX_RESULTS`].
pub fn scan_files(root: &Path) -> Vec<String> {
    let mut results = walk_files(root, usize::MAX);
    results.truncate(MAX_RESULTS);
    results
}

/// The completion index: the same walk as [`scan_files`], kept to
/// [`INDEX_LIMIT`] files.
pub fn index_files(root: &Path) -> Vec<String> {
    walk_files(root, INDEX_LIMIT)
}

fn walk_files(root: &Path, limit: usize) -> Vec<String> {
    let ignore = load_gitignore(root);
    let mut results = Vec::new();
    walk_dir(root, root, &ignore, &mut results, 0, limit);
    results.sort();
    results
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    ignore: &GitignoreFilter,
    out: &mut Vec<String>,
    depth: usize,
    limit: usize,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= limit {
            return;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        // Skip hidden files/dirs and common noise.
        if name_str.starts_with('.') && name_str != ".gitignore" {
            continue;
        }
        // Skip heavy dirs that should never appear in a picker.
        if is_skip_dir(&name_str) {
            continue;
        }

        let full_path = entry.path();
        let rel = full_path
            .strip_prefix(root)
            .unwrap_or(&full_path)
            .to_string_lossy()
            .to_string();

        if ignore.is_ignored(&rel) {
            continue;
        }

        // Inspect the entry's own type via `file_type()` rather than
        // `full_path.is_dir()`/`is_file()`, which follow symlinks. A symlink
        // pointing at an ancestor would otherwise be reported as a directory
        // and pull us into infinite recursion (stack overflow). `file_type()`
        // does not follow links, so symlinks are skipped outright.
        let ftype = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };

        if ftype.is_symlink() {
            // Never follow symlinks.
            continue;
        }
        if ftype.is_dir() {
            // Bound the descent so a runaway tree can't overflow the stack.
            if depth < MAX_SCAN_DEPTH {
                walk_dir(root, &full_path, ignore, out, depth + 1, limit);
            }
        } else if ftype.is_file() {
            // Skip likely binary files by extension.
            if is_likely_binary(&rel) {
                continue;
            }
            out.push(rel);
        }
    }
}

fn is_skip_dir(name: &str) -> bool {
    matches!(
        name,
        "target"
            | "node_modules"
            | ".git"
            | "__pycache__"
            | "dist"
            | "build"
            | ".next"
            | ".nuxt"
            | "vendor"
            | "Pods"
            | ".tox"
            | ".venv"
            | "venv"
            | ".cache"
    )
}

fn is_likely_binary(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "bmp"
            | "ico"
            | "webp"
            | "avif"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "eot"
            | "zip"
            | "tar"
            | "gz"
            | "bz2"
            | "xz"
            | "zst"
            | "7z"
            | "rar"
            | "mp3"
            | "mp4"
            | "avi"
            | "mov"
            | "mkv"
            | "webm"
            | "pdf"
            | "class"
            | "o"
            | "so"
            | "dylib"
            | "dll"
            | "exe"
            | "wasm"
            | "sqlite"
            | "db"
    )
}

// ---------------------------------------------------------------------------
// Minimal .gitignore parser
// ---------------------------------------------------------------------------

struct GitignoreFilter {
    patterns: Vec<GitignorePattern>,
}

enum GitignorePattern {
    /// Match against relative path (glob-style, prefix).
    Pattern(String),
    /// Negation: un-ignore.
    Negation(String),
}

impl GitignoreFilter {
    fn is_ignored(&self, rel_path: &str) -> bool {
        let mut ignored = false;
        for p in &self.patterns {
            match p {
                GitignorePattern::Pattern(pat) => {
                    if gitignore_matches(pat, rel_path) {
                        ignored = true;
                    }
                }
                GitignorePattern::Negation(pat) => {
                    if gitignore_matches(pat, rel_path) {
                        ignored = false;
                    }
                }
            }
        }
        ignored
    }
}

fn load_gitignore(root: &Path) -> GitignoreFilter {
    let gi_path = root.join(".gitignore");
    let content = match std::fs::read_to_string(&gi_path) {
        Ok(c) => c,
        Err(_) => return GitignoreFilter { patterns: vec![] },
    };
    let patterns = content
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let trimmed = l.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some(neg) = trimmed.strip_prefix('!') {
                Some(GitignorePattern::Negation(neg.to_string()))
            } else {
                // Strip trailing slashes from dir patterns for matching.
                let pat = trimmed.trim_end_matches('/');
                Some(GitignorePattern::Pattern(pat.to_string()))
            }
        })
        .collect();
    GitignoreFilter { patterns }
}

/// Very small subset of gitignore matching. Handles:
/// - literal names ("target", "*.rs")
/// - dir prefix ("build/")
/// - glob star ("*.log")
fn gitignore_matches(pattern: &str, path: &str) -> bool {
    // Exact filename match.
    if let Some(fname) = Path::new(path).file_name().and_then(|f| f.to_str())
        && pattern == fname
    {
        return true;
    }
    // Exact relative path match.
    if pattern == path {
        return true;
    }
    // Directory-prefix match (e.g. pattern "src" matches "src/main.rs").
    // We match only on `pattern + "/"` so that a bare directory name does
    // not also hide files whose name merely begins with the pattern text
    // (e.g. "src" must not ignore "srcmap.js"). Exact name/path matches are
    // handled above.
    if path.starts_with(&format!("{}/", pattern)) {
        return true;
    }
    // Simple glob: *.ext
    if let Some(suffix) = pattern.strip_prefix('*') {
        return path.ends_with(suffix);
    }
    // Simple glob: prefix*
    if let Some(prefix) = pattern.strip_suffix('*') {
        return path.starts_with(prefix);
    }
    false
}

// ---------------------------------------------------------------------------
// Fuzzy matching
// ---------------------------------------------------------------------------

/// A simple fuzzy match: every character in `query` must appear in `candidate`
/// in order, but not necessarily contiguously. Returns a score (higher is
/// better) or `None` if no match.
pub fn fuzzy_match(query: &str, candidate: &str) -> Option<i64> {
    fuzzy_match_indices(query, candidate).map(|(score, _)| score)
}

/// Like [`fuzzy_match`], but also returns the matched character indices into
/// `candidate` (computed on its lowercased form, so they line up with the
/// original for ASCII candidates). Useful for highlighting the matched chars.
/// An empty query matches everything with a neutral score and no highlights.
pub fn fuzzy_match_indices(query: &str, candidate: &str) -> Option<(i64, Vec<usize>)> {
    if query.is_empty() {
        return Some((0, Vec::new()));
    }
    let query_lower = query.to_lowercase();
    let cand_lower = candidate.to_lowercase();

    let mut qi = 0;
    let mut score: i64 = 0;
    let mut last_match_pos: Option<usize> = None;
    let q_chars: Vec<char> = query_lower.chars().collect();
    let c_chars: Vec<char> = cand_lower.chars().collect();
    let mut positions: Vec<usize> = Vec::with_capacity(q_chars.len());

    for (ci, &cc) in c_chars.iter().enumerate() {
        if qi >= q_chars.len() {
            break;
        }
        if cc == q_chars[qi] {
            // Bonus for consecutive matches.
            if let Some(lp) = last_match_pos
                && ci == lp + 1
            {
                score += 10;
            }
            // Bonus for matching at path segment boundaries (after '/' or '_').
            if ci == 0 || c_chars[ci - 1] == '/' || c_chars[ci - 1] == '_' || c_chars[ci - 1] == '-'
            {
                score += 5;
            }
            score += 1;
            positions.push(ci);
            last_match_pos = Some(ci);
            qi += 1;
        }
    }

    if qi == q_chars.len() {
        // Prefer shorter candidates.
        score -= (c_chars.len() as i64).min(50);
        // The query as one stretch from the start of the text (past a
        // leading `/`) beats one from the start of a later word, which beats
        // letters picked from anywhere. A short query then finds the name it
        // begins before the names it only sits inside.
        let first = usize::from(c_chars.first() == Some(&'/'));
        let at = |p: usize| c_chars.get(p..p + q_chars.len()) == Some(q_chars.as_slice());
        if at(first) {
            score += 100;
        } else if (first + 1..c_chars.len())
            .any(|p| matches!(c_chars[p - 1], '/' | '_' | '-' | ' ' | '.' | ':' | '(') && at(p))
        {
            score += 40;
        }
        Some((score, positions))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Completion
// ---------------------------------------------------------------------------

/// An entry a UI script adds to the completion (`rb.ui.mention.register`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionEntry {
    /// What the list shows.
    pub label: String,
    /// What goes after the `@` when the entry is chosen.
    pub insert: String,
    /// A dimmed note beside the label.
    pub detail: Option<String>,
}

/// The mention the cursor is in: where its `@` sits and what is typed after
/// it. A mention starts at the start of the text or after whitespace, so
/// `me@example.com` is none, and it ends at the first whitespace, so a space
/// closes it.
pub fn mention_at(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let before = &text[..cursor];
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let query = before[start..].strip_prefix('@')?;
    Some((start, query))
}

/// Whether a mention's text names a path to step through, not a name to
/// search for: it holds a `/` (`src/ru`, `./x`, `../x`, `/abs`, `~/x`), or
/// is `~`.
pub fn is_path_query(query: &str) -> bool {
    query.contains('/') || query == "~"
}

/// One name a path completion offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathEntry {
    /// The path as it replaces the query: the typed directory, the name, and
    /// a `/` after a directory.
    pub text: String,
    pub dir: bool,
}

/// The files of `paths` the query matches, best first, at most `limit`. The
/// match is the fuzzy one of every picker: the query's letters in order,
/// scored for runs, word starts and a short path. A path with whitespace is
/// out, since a mention ends at whitespace.
pub fn fuzzy_paths(query: &str, paths: &[String], limit: usize) -> Vec<String> {
    let wanted: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let mut scored: Vec<(bool, i64, &str)> = paths
        .iter()
        .filter(|path| !path.contains(char::is_whitespace) && holds_in_order(&wanted, path))
        .filter_map(|path| {
            let score = fuzzy_match(query, path)?;
            Some((path.eq_ignore_ascii_case(query), score, path.as_str()))
        })
        .collect();
    scored.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(b.2)));
    scored.truncate(limit);
    scored
        .into_iter()
        .map(|(_, _, path)| path.to_string())
        .collect()
}

/// Whether `text` holds the `wanted` letters in order, ignoring case. The
/// cheap test that runs before the scoring, which allocates.
fn holds_in_order(wanted: &[char], text: &str) -> bool {
    let mut next = wanted.iter();
    let mut want = next.next();
    for c in text.chars().flat_map(char::to_lowercase) {
        if want == Some(&c) {
            want = next.next();
        }
        if want.is_none() {
            return true;
        }
    }
    want.is_none()
}

/// The entries of one directory the query steps into. The query's last `/`
/// splits it: what comes before names the directory (`/abs/`, `~/`, `./`,
/// `../`, or a path under `working_dir`) and what comes after filters its
/// names. An empty query lists `working_dir` itself. Directories lead and
/// carry a `/`, and a name that starts with `.` shows only for a leaf that
/// starts with one, which lists no other. Inside `working_dir` the walk's ignore rules apply (the
/// root `.gitignore`, `target`, `node_modules` and the rest) unless the
/// directory is itself one of the ignored, or the name is typed whole.
pub fn path_entries(
    query: &str,
    working_dir: Option<&Path>,
    home: Option<&Path>,
    limit: usize,
) -> Vec<PathEntry> {
    if query == "~" {
        return vec![PathEntry {
            text: "~/".into(),
            dir: true,
        }];
    }
    let (typed_dir, leaf) = match query.rfind('/') {
        Some(at) => query.split_at(at + 1),
        None => ("", query),
    };
    let base = if typed_dir.is_empty() {
        working_dir.map(Path::to_path_buf)
    } else if typed_dir.starts_with('/') {
        Some(PathBuf::from(typed_dir))
    } else if let Some(rest) = typed_dir.strip_prefix("~/") {
        home.map(|home| home.join(rest))
    } else {
        working_dir.map(|dir| dir.join(typed_dir))
    };
    let Some(base) = base else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    // The ignore rules judge a name by its path under the working directory.
    let ignore = working_dir.and_then(|root| {
        let mut parts: Vec<&str> = Vec::new();
        for part in base.strip_prefix(root).ok()?.components() {
            match part {
                std::path::Component::Normal(name) => parts.push(name.to_str()?),
                std::path::Component::CurDir => {}
                _ => return None,
            }
        }
        let rel = parts.join("/");
        let filter = load_gitignore(root);
        let held_out = parts.iter().any(|part| is_skip_dir(part)) || filter.is_ignored(&rel);
        (rel.is_empty() || !held_out).then_some((filter, rel))
    });
    let show_hidden = leaf.starts_with('.');
    let mut found: Vec<(bool, i64, bool, String)> = Vec::new();
    for entry in entries.flatten().take(MAX_DIR_ENTRIES) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.contains(char::is_whitespace) || (name.starts_with('.') && !show_hidden) {
            continue;
        }
        let typed_whole = name == leaf;
        if !typed_whole && let Some((ignore, rel)) = &ignore {
            let under = if rel.is_empty() {
                name.to_string()
            } else {
                format!("{rel}/{name}")
            };
            if is_skip_dir(name) || ignore.is_ignored(&under) {
                continue;
            }
        }
        // A leaf that starts with `.` asks for the hidden names.
        if show_hidden && !name.starts_with('.') {
            continue;
        }
        let score = if leaf.is_empty() {
            0
        } else if let Some(score) = fuzzy_match(leaf, name) {
            score
        } else {
            continue;
        };
        // A link to a directory steps like one.
        let dir = match entry.file_type() {
            Ok(kind) if kind.is_symlink() => {
                std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir())
            }
            Ok(kind) => kind.is_dir(),
            Err(_) => continue,
        };
        let text = format!("{typed_dir}{name}{}", if dir { "/" } else { "" });
        found.push((typed_whole, score, dir, text));
    }
    // The name typed whole, then the best match, then directories before
    // files, then the name.
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.cmp(&a.1))
            .then(b.2.cmp(&a.2))
            .then_with(|| a.3.to_lowercase().cmp(&b.3.to_lowercase()))
    });
    found.truncate(limit);
    found
        .into_iter()
        .map(|(_, _, dir, text)| PathEntry { text, dir })
        .collect()
}

// ---------------------------------------------------------------------------
// @-mention expansion
// ---------------------------------------------------------------------------

/// Find all `@path` mentions in input text. Returns the mentioned paths
/// (relative paths without the `@` prefix).
pub fn extract_mentions(input: &str) -> Vec<String> {
    let mut mentions = Vec::new();
    for part in input.split_whitespace() {
        if let Some(path) = part.strip_prefix('@') {
            // Strip the punctuation that wraps a mention. Only the end loses a
            // `.`: a path starts with one (`./x`, `../x`, `.env`).
            let path = path
                .trim_start_matches(&['(', '"', '\''][..])
                .trim_end_matches(&[',', ';', ':', '!', '?', '.', '(', ')', '"', '\''][..]);
            if !path.is_empty() && !mentions.contains(&path.to_string()) {
                mentions.push(path.to_string());
            }
        }
    }
    mentions
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_match_basic() {
        assert!(fuzzy_match("foo", "src/foo.rs").is_some());
        assert!(fuzzy_match("foo", "bar/baz.rs").is_none());
        assert!(fuzzy_match("sfr", "src/foo.rs").is_some());
    }

    #[test]
    fn fuzzy_match_ranks_prefix_then_word_start_then_scatter() {
        let prefix = fuzzy_match("th", "/theme").unwrap();
        let word = fuzzy_match("th", "/set-theme").unwrap();
        let scatter = fuzzy_match("th", "/health").unwrap();
        assert!(prefix > word, "{prefix} > {word}");
        assert!(word > scatter, "{word} > {scatter}");
    }

    #[test]
    fn fuzzy_match_prefers_consecutive() {
        let consecutive = fuzzy_match("abc", "xabc").unwrap();
        let spread = fuzzy_match("abc", "a_X_b_Y_c").unwrap();
        assert!(consecutive > spread);
    }

    #[test]
    fn fuzzy_match_case_insensitive() {
        assert!(fuzzy_match("RS", "src/main.rs").is_some());
        assert!(fuzzy_match("main", "src/MAIN.rs").is_some());
    }

    #[test]
    fn extract_mentions_reads_paths_once_each_without_punctuation_or_emails() {
        for (input, want) in [
            (
                "look at @src/main.rs and @Cargo.toml please",
                vec!["src/main.rs", "Cargo.toml"],
            ),
            ("@foo.rs and @foo.rs again", vec!["foo.rs"]),
            ("see @foo.rs, and @bar.rs.", vec!["foo.rs", "bar.rs"]),
            // "user@host" does not start a word, so it is not a mention.
            (
                "email me user@example.com and @src/foo.rs",
                vec!["src/foo.rs"],
            ),
        ] {
            assert_eq!(extract_mentions(input), want, "{input}");
        }
    }

    #[test]
    fn extract_mentions_keeps_the_dots_a_path_starts_with() {
        assert_eq!(
            extract_mentions("see @./a.rs, @../b.rs and @.env. Also @~/c.rs and @/etc/d."),
            ["./a.rs", "../b.rs", ".env", "~/c.rs", "/etc/d"]
        );
        assert!(extract_mentions("a lone @ and @.. and @").is_empty());
    }

    #[test]
    fn mention_at_starts_at_the_start_or_after_whitespace() {
        for (text, cursor, want) in [
            ("@", 1, Some((0, ""))),
            ("@sr", 3, Some((0, "sr"))),
            ("look at @src/ma", 15, Some((8, "src/ma"))),
            ("a\n@x", 4, Some((2, "x"))),
            ("a\t@x", 4, Some((2, "x"))),
            // The cursor decides what is typed of it.
            ("look @src/main.rs now", 9, Some((5, "src"))),
            // An `@` inside a word is no mention.
            ("me@example.com", 14, None),
            ("me@", 3, None),
            ("foo@bar and @", 9, None),
            ("(@src", 5, None),
            // A space closes it.
            ("@src ", 5, None),
            ("", 0, None),
            ("plain", 5, None),
            // A cursor inside a multi-byte character reads up to its start.
            ("\u{e9}@a", 2, None),
        ] {
            assert_eq!(mention_at(text, cursor), want, "{text:?} at {cursor}");
        }
    }

    #[test]
    fn a_query_with_a_slash_or_a_lone_tilde_is_a_path() {
        for query in ["/", "/etc", "~/", "~", "./x", "../x", "src/ru"] {
            assert!(is_path_query(query), "{query}");
        }
        for query in ["", "main", "~x", "a.b", ".."] {
            assert!(!is_path_query(query), "{query}");
        }
    }

    #[test]
    fn fuzzy_paths_rank_the_name_typed_whole_then_the_best_match() {
        let paths: Vec<String> = [
            "docs/readme.md",
            "src/main.rs",
            "src/runtime/main_loop.rs",
            "src/a file.rs",
            "tests/main.rs",
        ]
        .map(String::from)
        .into();
        assert_eq!(
            fuzzy_paths("main", &paths, 10),
            ["src/main.rs", "tests/main.rs", "src/runtime/main_loop.rs"]
        );
        // The name typed whole leads the paths that hold its letters.
        assert_eq!(
            fuzzy_paths("SRC/MAIN.RS", &paths, 10),
            ["src/main.rs", "src/runtime/main_loop.rs"]
        );
        // A path with a space cannot be a mention.
        assert!(fuzzy_paths("file", &paths, 10).is_empty());
        assert_eq!(fuzzy_paths("rs", &paths, 2).len(), 2);
        assert!(fuzzy_paths("zzz", &paths, 10).is_empty());
    }

    #[test]
    fn holds_in_order_ignores_case_and_wants_every_letter() {
        let wanted: Vec<char> = "mrs".chars().collect();
        assert!(holds_in_order(&wanted, "src/Main.RS"));
        assert!(!holds_in_order(&wanted, "src/rm.s"));
        assert!(holds_in_order(&[], "anything"));
    }

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (path, body) in [
            ("src/main.rs", "fn main() {}\n"),
            ("src/runtime/loop.rs", ""),
            ("src/runtime/draw.rs", ""),
            ("docs/guide.md", ""),
            ("docs/with space.md", ""),
            ("README.md", ""),
            ("logo.png", "png"),
            (".env", "SECRET=1"),
            (".hidden/inside.txt", ""),
            ("target/debug/out.o", ""),
            ("node_modules/pkg/index.js", ""),
            ("secret.txt", ""),
            ("build.log", ""),
            (".gitignore", "secret.txt\n*.log\n"),
        ] {
            let full = root.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        }
        dir
    }

    fn texts(entries: &[PathEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.text.as_str()).collect()
    }

    #[test]
    fn the_index_follows_the_walks_rules_and_stops_at_its_limit() {
        let dir = tree();
        let all = walk_files(dir.path(), usize::MAX);
        assert_eq!(
            all,
            [
                ".gitignore",
                "README.md",
                "docs/guide.md",
                "docs/with space.md",
                "src/main.rs",
                "src/runtime/draw.rs",
                "src/runtime/loop.rs",
            ],
            "no hidden files but .gitignore, no ignored, no skipped directories, no pictures"
        );
        assert_eq!(walk_files(dir.path(), 3).len(), 3);
        assert_eq!(index_files(dir.path()), all);
        assert_eq!(scan_files(dir.path()), all);
    }

    #[test]
    fn an_empty_query_lists_the_working_directory_directories_first() {
        let dir = tree();
        let entries = path_entries("", Some(dir.path()), None, 100);
        // Hidden, ignored and skipped names stay out, and so does a name
        // with a space (it cannot be a mention). A picture is a mention.
        assert_eq!(texts(&entries), ["docs/", "src/", "logo.png", "README.md"]);
        assert!(entries[0].dir && entries[1].dir && !entries[2].dir);
        assert_eq!(path_entries("", None, None, 100), []);
    }

    #[test]
    fn a_path_steps_one_directory_at_a_time() {
        let dir = tree();
        let root = Some(dir.path());
        assert_eq!(
            texts(&path_entries("src/", root, None, 100)),
            ["runtime/", "main.rs"]
                .map(|name| format!("src/{name}"))
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            texts(&path_entries("src/runtime/", root, None, 100)),
            ["src/runtime/draw.rs", "src/runtime/loop.rs"]
        );
        // The leaf is matched fuzzily against the names of that directory.
        assert_eq!(
            texts(&path_entries("src/ru", root, None, 100)),
            ["src/runtime/"]
        );
        assert_eq!(
            texts(&path_entries("src/zz", root, None, 100)),
            Vec::<&str>::new()
        );
        assert_eq!(
            texts(&path_entries("src/mr", root, None, 100)),
            ["src/main.rs"]
        );
        // A directory that is not there, or a file, lists nothing.
        assert!(path_entries("nope/", root, None, 100).is_empty());
        assert!(path_entries("README.md/", root, None, 100).is_empty());
        // `./` is the working directory, as typed.
        assert_eq!(
            texts(&path_entries("./", root, None, 100)),
            ["./docs/", "./src/", "./logo.png", "./README.md"]
        );
        assert_eq!(
            texts(&path_entries("./src/ma", root, None, 100)),
            ["./src/main.rs"]
        );
    }

    #[test]
    fn a_path_may_leave_the_working_directory() {
        let dir = tree();
        let inside = dir.path().join("src/runtime");
        let up = path_entries("../", Some(&inside), None, 100);
        assert_eq!(texts(&up), ["../runtime/", "../main.rs"]);
        let up_up = path_entries("../../doc", Some(&inside), None, 100);
        assert_eq!(texts(&up_up), ["../../docs/"]);
    }

    #[test]
    fn an_absolute_path_lists_that_directory() {
        let dir = tree();
        let query = format!("{}/", dir.path().display());
        let entries = path_entries(&query, None, None, 100);
        assert_eq!(
            texts(&entries),
            [
                "docs/",
                "node_modules/",
                "src/",
                "target/",
                "build.log",
                "logo.png",
                "README.md",
                "secret.txt"
            ]
            .map(|name| format!("{query}{name}"))
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
            "outside a working directory nothing is ignored but the hidden"
        );
        let hidden = path_entries(&format!("{query}."), None, None, 100);
        assert_eq!(
            texts(&hidden),
            [".env", ".hidden/", ".gitignore"]
                .map(|name| format!("{query}{name}"))
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        assert!(path_entries("/no/such/dir/", None, None, 100).is_empty());
    }

    #[test]
    fn a_home_path_lists_the_home_directory() {
        let home = tree();
        let entries = path_entries("~/sr", None, Some(home.path()), 100);
        assert_eq!(
            texts(&entries),
            ["~/src/", "~/secret.txt"],
            "the name that begins with the letters leads"
        );
        let entries = path_entries("~/src/", None, Some(home.path()), 100);
        assert_eq!(texts(&entries), ["~/src/runtime/", "~/src/main.rs"]);
        // With no home to name there is nothing to list.
        assert!(path_entries("~/", None, None, 100).is_empty());
        // `~` alone completes to its directory.
        assert_eq!(texts(&path_entries("~", None, None, 100)), ["~/"]);
    }

    #[test]
    fn the_ignore_rules_do_not_hide_what_is_typed_whole_or_walked_into() {
        let dir = tree();
        let root = Some(dir.path());
        // A name typed whole shows, ignored or not.
        assert_eq!(
            texts(&path_entries("secret.txt", root, None, 100)),
            ["secret.txt"]
        );
        assert!(path_entries("secret", root, None, 100).is_empty());
        assert_eq!(
            texts(&path_entries("./secret.txt", root, None, 100)),
            ["./secret.txt"]
        );
        // A directory the walk skips is listed once it is walked into.
        assert_eq!(
            texts(&path_entries("target/", root, None, 100)),
            ["target/debug/"]
        );
        assert_eq!(
            texts(&path_entries("target/debug/", root, None, 100)),
            ["target/debug/out.o"]
        );
        assert_eq!(
            texts(&path_entries("./.", root, None, 100)),
            ["./.env", "./.hidden/", "./.gitignore"]
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_link_to_a_directory_steps_like_one() {
        let dir = tree();
        std::os::unix::fs::symlink(dir.path().join("src"), dir.path().join("link")).unwrap();
        let entries = path_entries("./li", Some(dir.path()), None, 100);
        assert_eq!(
            entries,
            [PathEntry {
                text: "./link/".into(),
                dir: true
            }]
        );
        assert_eq!(
            texts(&path_entries("./link/", Some(dir.path()), None, 100)),
            ["./link/runtime/", "./link/main.rs"]
        );
    }

    #[test]
    fn the_candidates_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..30 {
            std::fs::write(dir.path().join(format!("f{n:02}.txt")), "").unwrap();
        }
        assert_eq!(path_entries("", Some(dir.path()), None, 10).len(), 10);
    }

    #[test]
    fn a_home_path_is_the_home_directory_and_any_other_is_the_working_directory() {
        let home = Path::new("/home/me");
        assert_eq!(
            expand_home("~/a/b", Some(home)),
            Some(PathBuf::from("/home/me/a/b"))
        );
        assert_eq!(
            expand_home("~", Some(home)),
            Some(PathBuf::from("/home/me"))
        );
        assert_eq!(expand_home("~/a", None), None);
        assert_eq!(expand_home("~user/a", Some(home)), None);
        assert_eq!(expand_home("a/~/b", Some(home)), None);
        assert_eq!(
            resolve_path("/abs/x", Path::new("/work")),
            PathBuf::from("/abs/x")
        );
        assert_eq!(
            resolve_path("./x", Path::new("/work")),
            PathBuf::from("/work/./x")
        );
    }

    #[test]
    fn read_mention_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let res = read_mention("no_such_file.xyz", dir.path(), mention_max_bytes());
        assert_eq!(res, MentionRead::NotFound);
    }

    #[test]
    fn read_mention_binary_nul() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("blob.bin"), b"abc\0def").unwrap();
        let res = read_mention("blob.bin", dir.path(), mention_max_bytes());
        assert_eq!(res, MentionRead::Binary);
    }

    #[test]
    fn read_mention_small_file_untruncated() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "line1\nline2\nline3").unwrap();
        let res = read_mention("a.txt", dir.path(), 1024);
        match res {
            MentionRead::Ok {
                content,
                line_count,
                truncated,
                original_bytes,
            } => {
                assert_eq!(content, "line1\nline2\nline3");
                assert_eq!(line_count, 3);
                assert!(!truncated);
                assert_eq!(original_bytes, 17);
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn read_mention_truncates_at_line_boundary() {
        let dir = tempfile::tempdir().unwrap();
        // 10 lines of "xxxxxxxxx\n" = 10 bytes each = 100 bytes total.
        let body: String = (0..10).map(|_| "xxxxxxxxx\n").collect();
        assert_eq!(body.len(), 100);
        std::fs::write(dir.path().join("big.txt"), &body).unwrap();

        // Cap at 35 bytes: lines end at byte offsets 10,20,30,40,...
        // The last newline <= 35 is at offset 29, so we keep bytes [..29] =
        // exactly 3 complete lines (no trailing newline).
        let res = read_mention("big.txt", dir.path(), 35);
        match res {
            MentionRead::Ok {
                content,
                line_count,
                truncated,
                original_bytes,
            } => {
                assert!(truncated);
                assert_eq!(original_bytes, 100);
                assert_eq!(line_count, 3);
                // Cut on a line boundary: no partial line, no trailing newline.
                assert_eq!(content, "xxxxxxxxx\nxxxxxxxxx\nxxxxxxxxx");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn mention_max_bytes_env_override() {
        // Saved/restored so the test doesn't leak into other tests.
        let prev = std::env::var("RUSTBUCKET_MENTION_MAX_BYTES").ok();
        unsafe {
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test changes the process environment"
            )]
            std::env::set_var("RUSTBUCKET_MENTION_MAX_BYTES", "128");
        }
        assert_eq!(mention_max_bytes(), 128);
        unsafe {
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test changes the process environment"
            )]
            std::env::set_var("RUSTBUCKET_MENTION_MAX_BYTES", "0");
        }
        // Zero is rejected; falls back to default.
        assert_eq!(mention_max_bytes(), DEFAULT_MENTION_MAX_BYTES);
        unsafe {
            match prev {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "ratchet: a test changes the process environment"
                )]
                Some(v) => std::env::set_var("RUSTBUCKET_MENTION_MAX_BYTES", v),
                #[expect(
                    clippy::disallowed_methods,
                    reason = "ratchet: a test changes the process environment"
                )]
                None => std::env::remove_var("RUSTBUCKET_MENTION_MAX_BYTES"),
            }
        }
    }

    #[test]
    fn gitignore_basic_patterns() {
        let filter = GitignoreFilter {
            patterns: vec![
                GitignorePattern::Pattern("target".to_string()),
                GitignorePattern::Pattern("src".to_string()),
                GitignorePattern::Pattern("*.log".to_string()),
            ],
        };
        assert!(filter.is_ignored("target"));
        assert!(filter.is_ignored("target/debug/app"));
        assert!(filter.is_ignored("app.log"));
        assert!(!filter.is_ignored("Cargo.toml"));
        // `src` ignores the `src/` directory tree but must NOT hide a file
        // whose name merely begins with "src" (regression: prefix match was
        // too broad).
        assert!(filter.is_ignored("src/foo.rs"));
        assert!(!filter.is_ignored("srcmap.js"));
    }

    #[test]
    fn gitignore_negation() {
        let filter = GitignoreFilter {
            patterns: vec![
                GitignorePattern::Pattern("*.log".to_string()),
                GitignorePattern::Negation("important.log".to_string()),
            ],
        };
        assert!(filter.is_ignored("debug.log"));
        assert!(!filter.is_ignored("important.log"));
    }

    #[test]
    fn is_skip_dir_common() {
        assert!(is_skip_dir("target"));
        assert!(is_skip_dir("node_modules"));
        assert!(is_skip_dir(".git"));
        assert!(!is_skip_dir("src"));
    }

    #[test]
    fn is_likely_binary_common() {
        assert!(is_likely_binary("img.png"));
        assert!(is_likely_binary("archive.zip"));
        assert!(!is_likely_binary("main.rs"));
        assert!(!is_likely_binary("lib.js"));
    }

    #[test]
    fn scan_files_respects_skip_dirs() {
        let dir = tempfile::tempdir().unwrap();
        // Create structure.
        std::fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();
        std::fs::create_dir(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("target/app.rs"), "// skip me").unwrap();
        std::fs::create_dir(dir.path().join("node_modules")).unwrap();
        std::fs::write(dir.path().join("node_modules/pkg.js"), "skip").unwrap();

        let files = scan_files(dir.path());
        assert!(files.contains(&"main.rs".to_string()));
        assert!(!files.iter().any(|f| f.starts_with("target/")));
        assert!(!files.iter().any(|f| f.starts_with("node_modules/")));
    }

    #[test]
    #[cfg(unix)]
    fn scan_files_does_not_follow_symlink_loop() {
        // Regression: a symlink pointing at an ancestor (here the root)
        // used to be followed by is_dir(), sending walk_dir into infinite
        // recursion -> stack overflow. With the not-following-symlinks fix
        // the link is simply skipped and the scan terminates.
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.rs"), "fn real() {}").unwrap();
        // `loop` -> root: the classic infinite-recursion trap.
        symlink(dir.path(), dir.path().join("loop")).unwrap();

        let files = scan_files(dir.path());
        // The real file is listed...
        assert!(files.contains(&"real.rs".to_string()));
        // ...and the symlink is neither descended into nor listed.
        assert!(!files.iter().any(|f| f.contains("loop")));
    }

    #[test]
    fn scan_files_depth_cap_bounds_descent() {
        // Regression: without the depth cap, an arbitrarily deep tree
        // recursed arbitrarily deep. A file planted beyond the cap must
        // not be reached, while one within range still is.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("top.rs"), "fn top() {}").unwrap();
        // Build a chain deeper than MAX_SCAN_DEPTH.
        let mut current = dir.path().to_path_buf();
        for i in 0..(MAX_SCAN_DEPTH + 3) {
            current = current.join(format!("d{i}"));
            std::fs::create_dir_all(&current).unwrap();
        }
        std::fs::write(current.join("deep.rs"), "fn deep() {}").unwrap();

        let files = scan_files(dir.path());
        // Within range: present.
        assert!(files.contains(&"top.rs".to_string()));
        // Beyond the cap: must NOT be descended into.
        assert!(!files.iter().any(|f| f.ends_with("deep.rs")));
    }
}
