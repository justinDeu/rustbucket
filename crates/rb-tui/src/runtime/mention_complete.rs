//! Completion of `@` mentions in the input's autocomplete popup.
//!
//! A mention starts at the start of the input or after whitespace
//! (`mention::mention_at`) and the popup lists what it can name while the
//! user keeps typing: the files of the working directory, matched fuzzily
//! over an index a thread builds; the entries of a path, when the text is
//! one (`mention::path_entries`); the session's MCP resources; and the
//! entries the UI's scripts register (`rb.ui.mention.register`).
//!
//! The popup asks at every frame, so the answer for one question is kept for a
//! second, and the walk of the tree never runs on the loop: a thread builds
//! the index and wakes the loop when it is done.

use super::*;
use crate::mention::{self, MAX_CANDIDATES};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// How long the index of a tree is trusted before the next mention rebuilds
/// it, with the old one serving meanwhile.
const INDEX_TTL: Duration = Duration::from_secs(20);

/// How long the answer for one question stands, so a file made since shows.
const ITEMS_TTL: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Index {
    root: Option<PathBuf>,
    paths: Arc<Vec<String>>,
    built: Option<Instant>,
    scanning: bool,
    /// Counts the changes of `paths`, so a cached answer knows it is old.
    generation: u64,
}

struct Answer {
    key: String,
    at: Instant,
    items: Vec<AcItem>,
}

/// The state behind mention completion: the file index, the thread that
/// builds it and the last answer.
pub(crate) struct MentionCompleter {
    index: Arc<Mutex<Index>>,
    /// Told when a scan lands, so the loop paints the files it found.
    wake: Arc<tokio::sync::Notify>,
    last: Mutex<Option<Answer>>,
    home: Option<PathBuf>,
}

impl MentionCompleter {
    pub(crate) fn new() -> Self {
        Self {
            index: Arc::default(),
            wake: Arc::default(),
            last: Mutex::new(None),
            home: std::env::var_os("HOME").map(PathBuf::from),
        }
    }

    /// What the loop waits on to repaint after a scan.
    pub(crate) fn wake(&self) -> Arc<tokio::sync::Notify> {
        self.wake.clone()
    }

    /// Start building the index of `root` when there is none, it is old, or it
    /// is of another tree. One scan runs at a time, off the loop.
    pub(crate) fn ensure(&self, root: &Path) {
        {
            let mut index = self.index.lock().unwrap();
            if index.root.as_deref() != Some(root) {
                index.root = Some(root.to_path_buf());
                index.paths = Arc::default();
                index.built = None;
                index.generation += 1;
            }
            let fresh = index.built.is_some_and(|at| at.elapsed() < INDEX_TTL);
            if fresh || index.scanning {
                return;
            }
            index.scanning = true;
        }
        let (index, wake, root) = (self.index.clone(), self.wake.clone(), root.to_path_buf());
        let spawned = std::thread::Builder::new()
            .name("rb-mention-index".into())
            .spawn({
                let (index, root) = (index.clone(), root);
                move || {
                    let paths = mention::index_files(&root);
                    let mut index = index.lock().unwrap();
                    // A scan of the tree the session has left is dropped.
                    if index.root.as_deref() == Some(root.as_path()) {
                        index.paths = Arc::new(paths);
                        index.built = Some(Instant::now());
                        index.generation += 1;
                    }
                    index.scanning = false;
                    wake.notify_one();
                }
            });
        if spawned.is_err() {
            index.lock().unwrap().scanning = false;
        }
    }

    fn paths(&self) -> (Arc<Vec<String>>, u64) {
        let index = self.index.lock().unwrap();
        (index.paths.clone(), index.generation)
    }

    /// Stand in for the home directory.
    #[cfg(test)]
    pub(crate) fn set_home(&mut self, home: Option<PathBuf>) {
        self.home = home;
    }
}

fn item(value: String, kind: &'static str, source: &str) -> AcItem {
    AcItem {
        value,
        description: String::new(),
        hint: None,
        kind,
        source: source.to_string(),
        insert: None,
    }
}

impl TuiRuntime {
    /// What the popup lists for the mention `@query` whose `@` sits at byte
    /// `at`: the entries of the scripts, the files or the entries of the
    /// path, and the MCP resources. Asking begins the index of the working
    /// directory when there is none, so the files come in while the user
    /// types.
    pub(crate) fn mention_items(&self, query: &str, at: usize) -> Vec<AcItem> {
        let text = &self.surface.input.text;
        let working_dir = self.snapshot.working_dir.as_deref().map(Path::new);
        if let Some(dir) = working_dir {
            self.mention.ensure(dir);
        }
        let (paths, generation) = self.mention.paths();
        let key = format!(
            "{query}\u{0}{}\u{0}{generation}\u{0}{}\u{0}{}",
            &text[..at],
            self.snapshot.mcp.resources.len(),
            working_dir.map_or(String::new(), |dir| dir.display().to_string()),
        );
        if let Ok(last) = self.mention.last.lock()
            && let Some(last) = last.as_ref()
            && last.key == key
            && last.at.elapsed() < ITEMS_TTL
        {
            return last.items.clone();
        }

        let path_like = mention::is_path_query(query);
        let mut items: Vec<AcItem> = Vec::new();

        // What the scripts register, when the text is a name to search for.
        let mut script: Vec<AcItem> = Vec::new();
        if !path_like && self.lua.has_mention_sources() {
            let ctx = serde_json::json!({
                "session_id": self.snapshot.session_id,
                "input": text,
                "trigger": at,
            });
            let (entries, errors) = self.lua.call_mention_sources(query, &ctx);
            if !errors.is_empty()
                && let Ok(mut failures) = self.lua.registries.handler_failures.lock()
            {
                failures.extend(errors);
            }
            for (source, entry) in entries {
                let matched = mention::fuzzy_match(query, &entry.label)
                    .or_else(|| mention::fuzzy_match(query, &entry.insert));
                if matched.is_none() {
                    continue;
                }
                script.push(AcItem {
                    value: entry.label,
                    description: entry.detail.unwrap_or_default(),
                    hint: None,
                    // The agents the shipped UI offers have a kind of their own.
                    kind: if source == "agents" {
                        "agent"
                    } else {
                        "plugin"
                    },
                    source,
                    insert: Some(entry.insert),
                });
            }
        }

        // The files: the entries of a path, the root's own for a bare `@`, or
        // the fuzzy matches over the index.
        let mut files: Vec<AcItem> = if path_like || query.is_empty() {
            mention::path_entries(
                query,
                working_dir,
                self.mention.home.as_deref(),
                MAX_CANDIDATES,
            )
            .into_iter()
            .map(|entry| {
                let kind = if entry.dir { "dir" } else { "file" };
                item(entry.text, kind, "path")
            })
            .collect()
        } else {
            mention::fuzzy_paths(query, &paths, MAX_CANDIDATES)
                .into_iter()
                .map(|path| item(path, "file", "file"))
                .collect()
        };

        // A name a file already has is the file's.
        script.retain(|entry| {
            let inserted = entry.insert.as_deref().unwrap_or(&entry.value).trim_end();
            !files.iter().any(|file| file.value == inserted)
        });
        items.append(&mut script);
        items.append(&mut files);

        if !path_like {
            for resource in &self.snapshot.mcp.resources {
                let name = format!("{}:{}", resource.server, resource.uri);
                if name.contains(char::is_whitespace)
                    || mention::fuzzy_match(query, &name).is_none()
                    || items.iter().any(|existing| existing.value == name)
                {
                    continue;
                }
                let mut entry = item(name, "mcp", "resource");
                entry.description = resource
                    .description
                    .clone()
                    .unwrap_or_else(|| resource.name.clone());
                items.push(entry);
            }
        }

        if let Ok(mut last) = self.mention.last.lock() {
            *last = Some(Answer {
                key,
                at: Instant::now(),
                items: items.clone(),
            });
        }
        items
    }
}
