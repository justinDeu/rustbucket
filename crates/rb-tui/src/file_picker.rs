//! @-mention fuzzy file picker.
//!
//! Typing `@` in insert mode opens a picker modal scoped to the session
//! working directory. Files are listed, fuzzy-filtered by the query typed
//! after `@`, and the selected path is inserted as `@relative/path`.
//! On submit, `@path` mentions are expanded into inline file content
//! the model receives.

use std::path::Path;

// ---------------------------------------------------------------------------
// File scanning
// ---------------------------------------------------------------------------

const MAX_RESULTS: usize = 200;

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

/// Read a mentioned file (relative to `working_dir`), truncating to the
/// last complete line under `max_bytes`. Returns content + line count +
/// whether it was truncated + the original byte size. Detects not-found
/// and binary (`\0`) files.
pub fn read_mention(path: &str, working_dir: &Path, max_bytes: u64) -> MentionRead {
    let full_path = working_dir.join(path);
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
/// exclusions. Returns relative paths sorted lexically.
pub fn scan_files(root: &Path) -> Vec<String> {
    let ignore = load_gitignore(root);
    let mut results = Vec::new();
    walk_dir(root, root, &ignore, &mut results, 0);
    results.sort();
    results.truncate(MAX_RESULTS);
    results
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    ignore: &GitignoreFilter,
    out: &mut Vec<String>,
    depth: usize,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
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
                walk_dir(root, &full_path, ignore, out, depth + 1);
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
// Picker state
// ---------------------------------------------------------------------------

/// An entry a UI script adds to the picker (`rb.ui.mention.register`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionEntry {
    /// What the list shows.
    pub label: String,
    /// What goes after the `@` when the entry is chosen.
    pub insert: String,
    /// A dimmed note beside the label.
    pub detail: Option<String>,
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
            // Strip surrounding punctuation that might wrap the mention.
            let path = path.trim_matches(&[',', ';', ':', '!', '?', '.', '(', ')', '"', '\''][..]);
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
