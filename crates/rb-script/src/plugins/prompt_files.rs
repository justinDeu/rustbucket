//! A plugin's `prompts/*.md` files (plugins 16.5): the one front matter
//! parser, and the replacement files a `prompt_replace` grant records.
//!
//! Resolution hashes the replacement files to decide a grant, and the
//! session's prompt registry applies them. Both read the same files through
//! the same parser, so the text that reaches the prompt is the text the
//! user approved.

use super::source::sha256_hex;
use rb_lua::PluginRoot;
use std::collections::BTreeMap;

/// Whether `rel` names a prompt file: `prompts/<name>.md`, directly in the
/// directory. Nested files are not prompt files.
pub fn is_prompt_file(rel: &str) -> bool {
    rel.strip_prefix("prompts/").is_some_and(|name| {
        name.ends_with(".md") && name.len() > ".md".len() && !name.contains('/')
    })
}

/// Split a `prompts/*.md` file into its front matter and its text. A
/// leading byte order mark is dropped, and a key given twice keeps its last
/// value.
pub fn split_front_matter(text: &str) -> (BTreeMap<String, String>, String) {
    let mut keys = BTreeMap::new();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Lines with their ends, so the text after the closing line is found by
    // the bytes read, whatever the line ends are.
    let mut lines = text.split_inclusive('\n');
    let mut consumed = match lines.next() {
        Some(first) if first.trim() == "---" => first.len(),
        _ => return (keys, text.trim().to_string()),
    };
    for line in lines {
        consumed += line.len();
        if line.trim() == "---" {
            return (keys, text[consumed..].trim().to_string());
        }
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim().trim_matches(['"', '\'']).to_string();
            keys.insert(key.trim().to_string(), value);
        }
    }
    // No closing line: the whole file is text.
    (BTreeMap::new(), text.trim().to_string())
}

/// The hash a grant records of one prompt file: the SHA-256 of the file as
/// it is on disk.
pub fn file_hash(raw: &str) -> String {
    sha256_hex(raw.as_bytes())
}

/// One replacement file of a plugin's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplacementFile {
    /// `prompts/<name>.md`.
    pub rel: String,
    /// The file as it is on disk.
    pub raw: String,
    /// The SHA-256 of `raw`.
    pub sha256: String,
}

/// The replacement files of a plugin, by the section their `replaces` names,
/// in file name order.
pub fn replacement_files(root: &PluginRoot) -> BTreeMap<String, Vec<ReplacementFile>> {
    let mut names = root.list("prompts");
    names.sort();
    let mut by_id: BTreeMap<String, Vec<ReplacementFile>> = BTreeMap::new();
    for name in names {
        let rel = format!("prompts/{name}");
        if !is_prompt_file(&rel) || !root.is_file(&rel) {
            continue;
        }
        let Some(raw) = root.read(&rel) else {
            continue;
        };
        let (keys, _) = split_front_matter(&raw);
        if let Some(id) = keys.get("replaces").filter(|id| !id.is_empty()) {
            by_id.entry(id.clone()).or_default().push(ReplacementFile {
                rel,
                sha256: file_hash(&raw),
                raw,
            });
        }
    }
    by_id
}

/// The hash a grant records for one section's replacement files: the file's
/// SHA-256, or for several files the SHA-256 of their sorted hashes joined.
pub fn combined_hash(files: &[ReplacementFile]) -> String {
    let mut hashes: Vec<&str> = files.iter().map(|f| f.sha256.as_str()).collect();
    hashes.sort();
    if hashes.len() == 1 {
        hashes[0].to_string()
    } else {
        sha256_hex(hashes.join("\n").as_bytes())
    }
}

/// The SHA-256 of each section's replacement text in a plugin's
/// `prompts/*.md` (plugins 16.5), as [`combined_hash`] makes it.
pub fn replacement_hashes(root: &PluginRoot) -> BTreeMap<String, String> {
    replacement_files(root)
        .into_iter()
        .map(|(id, files)| (id, combined_hash(&files)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_splits_from_the_text() {
        let (keys, text) = split_front_matter(
            "---\nid: git.rules\nband: context\nagents: [explore, writer]\n---\nCommit with care.\n",
        );
        assert_eq!(keys["id"], "git.rules");
        assert_eq!(keys["band"], "context");
        assert_eq!(keys["agents"], "[explore, writer]");
        assert_eq!(text, "Commit with care.");
        let (keys, text) = split_front_matter(
            "---\r\nid: a.b\r\nband: env\r\norder: 10\r\nagents: top\r\n---\r\nBody\r\n",
        );
        assert_eq!(keys["order"], "10");
        assert_eq!(text, "Body", "the line ends do not shift the text");
        let (keys, text) = split_front_matter("plain text\n");
        assert!(keys.is_empty());
        assert_eq!(text, "plain text");
    }

    #[test]
    fn a_byte_order_mark_and_a_repeated_key_read_the_same_everywhere() {
        let (keys, text) = split_front_matter("\u{feff}---\nreplaces: a\nreplaces: b\n---\nT\n");
        assert_eq!(keys["replaces"], "b", "the last value of a key holds");
        assert_eq!(text, "T");
    }

    #[test]
    fn only_files_directly_in_prompts_are_prompt_files() {
        assert!(is_prompt_file("prompts/brief.md"));
        assert!(!is_prompt_file("prompts/x/evil.md"));
        assert!(!is_prompt_file("prompts/.md"));
        assert!(!is_prompt_file("prompts/brief.txt"));
        assert!(!is_prompt_file("other/brief.md"));
    }
}
