//! What plugins keep in a session (`SessionRecord::entries`): the live list,
//! and what of it the log has not seen yet.
//!
//! A plugin writes while a turn holds the session's record, so the list lives
//! with the store, beside the log, and not in the record. [`LiveSession`] is
//! what the store keeps in memory for a session it writes: the list, how many
//! messages the transcript held at the last save (where a new entry is
//! anchored), and the session's parent (so a callback in a child can reach the
//! top-level session of its tree).
//!
//! The log takes the list as `entry` records, one per entry added at the end,
//! as a `state` record for a state value written again for a message the log
//! holds (replay coalesces it by plugin, key and message), and as one
//! `entries` record holding the whole list when a rewind cut it. Replay
//! applies them in order (`log.rs`).
//!
//! [`LiveSessions`] is the store's map of them. It also remembers the parent
//! of each session past the session's close, and which sessions were closed,
//! so a handler that runs after its session ended reaches the session's root
//! and cannot make a live state nothing will ever write.

use rb_schema::session::{PluginEntry, STATE_ENTRY_KIND};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};

/// The most bytes of JSON one entry's data may take. The log keeps every
/// entry for the life of the session, and a rewind needs the older ones.
pub const MAX_ENTRY_BYTES: usize = 256 * 1024;
/// The most entries one plugin keeps in a session. The cap is per owner, so
/// a plugin that writes on every message fills its own share and no one
/// else's.
pub const MAX_ENTRIES: usize = 10_000;
/// How many closed sessions the store remembers, to refuse a late write.
const CLOSED_KEPT: usize = 4096;

/// Why an entry was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryError {
    TooLarge {
        bytes: usize,
    },
    TooMany,
    /// The session ended: nothing writes its log any more.
    Closed,
}

impl std::fmt::Display for EntryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { bytes } => write!(
                f,
                "the data takes {bytes} bytes as JSON, over the {MAX_ENTRY_BYTES} an entry may hold"
            ),
            Self::TooMany => write!(
                f,
                "the plugin already holds {MAX_ENTRIES} entries in this session"
            ),
            Self::Closed => write!(f, "the session has ended"),
        }
    }
}

impl std::error::Error for EntryError {}

/// A state value as the log and the list name it: the plugin, the key and the
/// message it was written at.
type StateId = (String, String, usize);

/// The log lines that bring the log up to the list, and the state of the list
/// they were made from.
#[derive(Debug)]
pub struct Plan {
    /// Lines to append, each ending in a newline.
    pub body: String,
    len: usize,
    generation: u64,
}

/// One session the store writes, as far as plugins see it.
#[derive(Clone, Debug, Default)]
pub struct LiveSession {
    list: Vec<PluginEntry>,
    /// The first `logged` entries are in the log as they are in `list`, but
    /// for the values `dirty` names.
    logged: usize,
    /// The log holds something other than a prefix of `list`, and only a
    /// record of the whole list brings it up to date.
    rewritten: bool,
    generation: u64,
    /// The generation of the last change only a whole list repairs.
    rewrite_generation: u64,
    /// State values replaced in place, with the generation of the write. The
    /// log has the older value, or may: a plan in flight can carry it.
    dirty: HashMap<StateId, u64>,
    /// How many entries each owner has.
    counts: HashMap<String, usize>,
    messages: usize,
    parent: Option<String>,
}

impl LiveSession {
    /// A session whose log holds `list`.
    pub fn logged(list: Vec<PluginEntry>, messages: usize, parent: Option<String>) -> Self {
        let mut live = Self::unlogged(list, messages, parent);
        live.logged = live.list.len();
        live
    }

    /// A session with no log yet: the log's first write will hold `list`.
    pub fn unlogged(list: Vec<PluginEntry>, messages: usize, parent: Option<String>) -> Self {
        let mut live = Self {
            list,
            messages,
            parent,
            ..Self::default()
        };
        live.recount();
        live
    }

    fn recount(&mut self) {
        self.counts.clear();
        for entry in &self.list {
            *self.counts.entry(entry.plugin.clone()).or_default() += 1;
        }
    }

    pub fn entries(&self) -> &[PluginEntry] {
        &self.list
    }

    /// How many messages the transcript held at the last save.
    pub fn messages(&self) -> usize {
        self.messages
    }

    pub fn parent(&self) -> Option<&str> {
        self.parent.as_deref()
    }

    /// The transcript now holds `messages` messages, and the session's parent
    /// is `parent`.
    pub fn saw(&mut self, messages: usize, parent: Option<&str>) {
        // A transcript that got shorter was cut: what a plugin wrote after
        // the cut, which a write racing the cut may have left, goes with it.
        if messages < self.messages {
            self.truncate(messages);
        }
        self.messages = messages;
        if self.parent.as_deref() != parent {
            self.parent = parent.map(str::to_string);
        }
    }

    /// Put back a list and a message count taken before a change that did not
    /// reach the log, such as a rewind whose save failed.
    pub fn restore(&mut self, list: Vec<PluginEntry>, messages: usize) {
        self.messages = messages;
        self.replace(list);
    }

    /// The log was read after this state was made, and holds `logged`. A
    /// state with no entries of its own takes the log's. One whose list
    /// starts with the log's has those in the log already. Any other list
    /// differs from the log, and the next plan writes it whole.
    pub fn resync(&mut self, logged: Vec<PluginEntry>) {
        if self.list.is_empty() && !logged.is_empty() {
            self.logged = logged.len();
            self.list = logged;
            self.rewritten = false;
            self.dirty.clear();
            self.recount();
        } else if self.list.starts_with(&logged) {
            self.logged = logged.len();
        } else {
            self.logged = 0;
            self.rewritten = true;
            self.generation += 1;
            self.rewrite_generation = self.generation;
        }
    }

    fn owned(&self, plugin: &str) -> usize {
        self.counts.get(plugin).copied().unwrap_or(0)
    }

    fn push(&mut self, entry: PluginEntry) {
        *self.counts.entry(entry.plugin.clone()).or_default() += 1;
        self.list.push(entry);
    }

    /// Add an entry after the last message.
    pub fn append(&mut self, plugin: &str, kind: &str, data: Value) -> Result<(), EntryError> {
        check_size(&data)?;
        if self.owned(plugin) >= MAX_ENTRIES {
            return Err(EntryError::TooMany);
        }
        self.generation += 1;
        self.push(PluginEntry {
            plugin: plugin.to_string(),
            kind: kind.to_string(),
            at_message: self.messages,
            data,
        });
        Ok(())
    }

    /// The value of `key` for `plugin`: the newest `state` write in the list.
    pub fn state(&self, plugin: &str, key: &str) -> Option<&Value> {
        self.list
            .iter()
            .rev()
            .find(|entry| is_state(entry, plugin, key))
            .and_then(|entry| entry.data.get("value"))
    }

    /// Write `key` for `plugin`. A write for the message the key was last
    /// written at replaces that write, so a plugin that sets a value on every
    /// callback leaves one entry per message. A value equal to the current one
    /// adds nothing.
    pub fn set_state(&mut self, plugin: &str, key: &str, value: Value) -> Result<(), EntryError> {
        let data = json!({ "key": key, "value": value });
        check_size(&data)?;
        if self.state(plugin, key) == data.get("value") {
            return Ok(());
        }
        let here = self.messages;
        let same = self
            .list
            .iter()
            .rposition(|entry| is_state(entry, plugin, key))
            .filter(|&index| self.list[index].at_message == here);
        if let Some(index) = same {
            self.generation += 1;
            self.list[index].data = data;
            // Whether the log has the entry is not known here: a plan in
            // flight may carry it without `logged` counting it yet. The
            // next plan settles it, with a record of this one value.
            self.dirty
                .insert((plugin.to_string(), key.to_string(), here), self.generation);
            return Ok(());
        }
        if self.owned(plugin) >= MAX_ENTRIES {
            return Err(EntryError::TooMany);
        }
        self.generation += 1;
        self.push(PluginEntry {
            plugin: plugin.to_string(),
            kind: STATE_ENTRY_KIND.to_string(),
            at_message: here,
            data,
        });
        Ok(())
    }

    /// The transcript was cut back to `keep` messages: entries written after
    /// the cut go.
    pub fn truncate(&mut self, keep: usize) {
        let before = self.list.len();
        self.list.retain(|entry| entry.at_message <= keep);
        if self.list.len() != before {
            self.generation += 1;
            self.rewritten = true;
            self.rewrite_generation = self.generation;
            self.recount();
        }
        self.logged = self.logged.min(self.list.len());
    }

    /// Replace the list, as a rewind that built a whole record does.
    pub fn replace(&mut self, list: Vec<PluginEntry>) {
        if list == self.list {
            return;
        }
        self.list = list;
        self.generation += 1;
        self.rewritten = true;
        self.rewrite_generation = self.generation;
        self.logged = self.logged.min(self.list.len());
        self.recount();
    }

    /// The lines the log lacks, or `None` when it has everything.
    pub fn plan(&self) -> Option<Plan> {
        let mut body = String::new();
        if self.rewritten {
            super::log::push_entries(&mut body, &self.list);
        } else {
            for entry in &self.list[self.logged.min(self.list.len())..] {
                super::log::push_entry(&mut body, entry);
            }
            // A value rewritten after the log took its entry: one record for
            // it, whatever the entry's size, not the whole list.
            let mut owed: Vec<(usize, &PluginEntry)> = self
                .dirty
                .keys()
                .filter_map(|(plugin, key, at)| {
                    let index = self.list.iter().rposition(|entry| {
                        entry.at_message == *at && is_state(entry, plugin, key)
                    })?;
                    (index < self.logged).then(|| (index, &self.list[index]))
                })
                .collect();
            owed.sort_by_key(|(index, _)| *index);
            for (_, entry) in owed {
                super::log::push_state(&mut body, entry);
            }
        }
        if body.is_empty() {
            return None;
        }
        Some(Plan {
            body,
            len: self.list.len(),
            generation: self.generation,
        })
    }

    /// The lines that make a new log hold the list, for a log written whole
    /// from a snapshot of it. Committed like any plan, so what changed while
    /// the log was written stays owed.
    pub fn whole_plan(&self) -> Plan {
        let mut body = String::new();
        if !self.list.is_empty() {
            super::log::push_entries(&mut body, &self.list);
        }
        Plan {
            body,
            len: self.list.len(),
            generation: self.generation,
        }
    }

    /// `plan` reached the log. Changes made since stay for the next plan.
    pub fn committed(&mut self, plan: &Plan) {
        // A change only a whole list repairs, made after the plan, is not
        // in what the plan wrote: the log is not known to be a prefix of the
        // list any more. Anything else made since is an append at the end or
        // a value rewritten, and the next plan has both.
        if self.rewrite_generation <= plan.generation {
            self.logged = plan.len.min(self.list.len());
            self.rewritten = false;
            self.dirty.retain(|_, written| *written > plan.generation);
        }
    }
}

/// The live state of every session the store writes, and what outlives a
/// session's close: where it sat in its tree, and that it ended.
#[derive(Debug, Default)]
pub struct LiveSessions {
    open: HashMap<String, LiveSession>,
    /// Each session's parent, for the sessions seen since the root of their
    /// tree was last opened. A child's link stays after the child closes: a
    /// handler that runs late still reaches the root through it.
    parents: HashMap<String, String>,
    /// The sessions closed lately, oldest first. A write for one is refused.
    closed: VecDeque<String>,
    closed_set: HashSet<String>,
}

impl LiveSessions {
    pub fn get(&self, id: &str) -> Option<&LiveSession> {
        self.open.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut LiveSession> {
        self.open.get_mut(id)
    }

    /// Make `session` the live state of `id`, in place of any, and open the
    /// session again if it was closed.
    pub fn insert(&mut self, id: &str, session: LiveSession) {
        self.reopen(id);
        self.link(id, session.parent());
        self.open.insert(id.to_string(), session);
    }

    /// The live state of `id` as a save of its record sees it, made with
    /// `make` when it has none.
    pub fn saw(
        &mut self,
        id: &str,
        make: impl FnOnce() -> LiveSession,
        messages: usize,
        parent: Option<&str>,
    ) {
        self.reopen(id);
        self.link(id, parent);
        self.open
            .entry(id.to_string())
            .or_insert_with(make)
            .saw(messages, parent);
    }

    /// The live state of `id` for a plugin to change: made empty when the
    /// session has none yet, for one nothing has saved. Refused for a session
    /// that closed, which nothing writes any more.
    pub fn writable(&mut self, id: &str) -> Result<&mut LiveSession, EntryError> {
        if self.closed_set.contains(id) {
            return Err(EntryError::Closed);
        }
        Ok(self
            .open
            .entry(id.to_string())
            .or_insert_with(|| LiveSession::unlogged(Vec::new(), 0, None)))
    }

    /// `id` ended. Its entries are gone from memory, and a write for it is
    /// refused. A top-level session's close forgets the links of its tree.
    pub fn close(&mut self, id: &str) {
        self.open.remove(id);
        if self.closed_set.insert(id.to_string()) {
            self.closed.push_back(id.to_string());
            while self.closed.len() > CLOSED_KEPT {
                if let Some(old) = self.closed.pop_front() {
                    self.closed_set.remove(&old);
                }
            }
        }
        if !self.parents.contains_key(id) {
            let below: Vec<String> = self
                .parents
                .keys()
                .filter(|child| self.root(child) == id)
                .cloned()
                .collect();
            for child in below {
                self.parents.remove(&child);
            }
        }
    }

    /// The session at the top of the tree `id` belongs to: `id` itself when
    /// it has no parent the store knows of.
    pub fn root(&self, id: &str) -> String {
        let mut current = id;
        // A tree is a few levels deep. The bound keeps a damaged parent
        // link, one that loops, from hanging the caller.
        for _ in 0..32 {
            match self.parents.get(current) {
                Some(parent) => current = parent,
                None => break,
            }
        }
        current.to_string()
    }

    fn reopen(&mut self, id: &str) {
        if self.closed_set.remove(id) {
            self.closed.retain(|closed| closed != id);
        }
    }

    fn link(&mut self, id: &str, parent: Option<&str>) {
        match parent {
            Some(parent) => {
                if self.parents.get(id).map(String::as_str) != Some(parent) {
                    self.parents.insert(id.to_string(), parent.to_string());
                }
            }
            None => {
                self.parents.remove(id);
            }
        }
    }
}

/// Put a state value into `list` the way the log's `state` record means it:
/// replace the value written for that message, or add the entry when the list
/// has none.
pub fn apply_state(list: &mut Vec<PluginEntry>, plugin: &str, key: &str, at: usize, value: Value) {
    let data = json!({ "key": key, "value": value });
    let found = list
        .iter()
        .rposition(|entry| entry.at_message == at && is_state(entry, plugin, key));
    match found {
        Some(index) => list[index].data = data,
        None => list.push(PluginEntry {
            plugin: plugin.to_string(),
            kind: STATE_ENTRY_KIND.to_string(),
            at_message: at,
            data,
        }),
    }
}

fn is_state(entry: &PluginEntry, plugin: &str, key: &str) -> bool {
    entry.kind == STATE_ENTRY_KIND
        && entry.plugin == plugin
        && entry.data.get("key").and_then(Value::as_str) == Some(key)
}

fn check_size(data: &Value) -> Result<(), EntryError> {
    let bytes = serde_json::to_vec(data).map_or(usize::MAX, |bytes| bytes.len());
    if bytes > MAX_ENTRY_BYTES {
        return Err(EntryError::TooLarge { bytes });
    }
    Ok(())
}

/// `list` cut back to what a transcript of `keep` messages holds.
pub fn kept(list: &[PluginEntry], keep: usize) -> Vec<PluginEntry> {
    list.iter()
        .filter(|entry| entry.at_message <= keep)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(messages: usize) -> LiveSession {
        LiveSession::logged(Vec::new(), messages, None)
    }

    fn value(live: &LiveSession, key: &str) -> Option<Value> {
        live.state("plugin:a", key).cloned()
    }

    #[test]
    fn an_entry_is_anchored_after_the_last_message() {
        let mut live = session(3);
        live.append("plugin:a", "mark", json!({ "n": 1 })).unwrap();
        live.saw(5, None);
        live.append("plugin:a", "mark", json!({ "n": 2 })).unwrap();
        let at: Vec<usize> = live.entries().iter().map(|e| e.at_message).collect();
        assert_eq!(at, [3, 5]);
    }

    #[test]
    fn writes_of_a_key_for_one_message_leave_one_entry() {
        let mut live = session(2);
        live.set_state("plugin:a", "k", json!(1)).unwrap();
        live.set_state("plugin:a", "k", json!(2)).unwrap();
        live.set_state("plugin:a", "k", json!(3)).unwrap();
        assert_eq!(live.entries().len(), 1);
        assert_eq!(value(&live, "k"), Some(json!(3)));
        live.saw(4, None);
        live.set_state("plugin:a", "k", json!(4)).unwrap();
        assert_eq!(live.entries().len(), 2);
        assert_eq!(value(&live, "k"), Some(json!(4)));
    }

    #[test]
    fn a_value_equal_to_the_current_one_adds_nothing() {
        let mut live = session(1);
        live.set_state("plugin:a", "k", json!({ "a": [1, 2] }))
            .unwrap();
        live.saw(9, None);
        live.set_state("plugin:a", "k", json!({ "a": [1, 2] }))
            .unwrap();
        assert_eq!(live.entries().len(), 1);
    }

    #[test]
    fn keys_and_owners_do_not_cross() {
        let mut live = session(1);
        live.set_state("plugin:a", "k", json!("a")).unwrap();
        live.set_state("plugin:b", "k", json!("b")).unwrap();
        live.set_state("plugin:a", "other", json!("o")).unwrap();
        assert_eq!(value(&live, "k"), Some(json!("a")));
        assert_eq!(live.state("plugin:b", "k"), Some(&json!("b")));
        assert_eq!(value(&live, "other"), Some(json!("o")));
        assert_eq!(live.entries().len(), 3);
    }

    #[test]
    fn a_shorter_transcript_cuts_the_entries_it_no_longer_has() {
        let mut live = session(8);
        live.append("plugin:a", "mark", json!(1)).unwrap();
        live.saw(10, None);
        live.append("plugin:a", "mark", json!(2)).unwrap();
        live.saw(6, None);
        assert_eq!(live.entries().len(), 0);
        live.saw(9, None);
        live.append("plugin:a", "mark", json!(3)).unwrap();
        live.saw(9, None);
        assert_eq!(
            live.entries().len(),
            1,
            "a transcript that did not shrink cuts nothing"
        );
    }

    #[test]
    fn a_cut_brings_back_the_value_before_it() {
        let mut live = session(2);
        live.set_state("plugin:a", "k", json!("old")).unwrap();
        live.saw(6, None);
        live.set_state("plugin:a", "k", json!("new")).unwrap();
        live.truncate(4);
        assert_eq!(value(&live, "k"), Some(json!("old")));
        live.truncate(1);
        assert_eq!(value(&live, "k"), None);
        assert!(live.entries().is_empty());
    }

    #[test]
    fn an_entry_at_the_cut_stays_and_one_after_it_goes() {
        let mut live = session(4);
        live.append("plugin:a", "mark", json!(1)).unwrap();
        live.saw(5, None);
        live.append("plugin:a", "mark", json!(2)).unwrap();
        live.truncate(4);
        assert_eq!(live.entries().len(), 1);
        assert_eq!(live.entries()[0].data, json!(1));
    }

    #[test]
    fn appends_reach_the_log_as_entry_lines_and_only_once() {
        let mut live = session(1);
        assert!(live.plan().is_none());
        live.append("plugin:a", "mark", json!(1)).unwrap();
        let plan = live.plan().unwrap();
        assert_eq!(plan.body.lines().count(), 1);
        assert!(plan.body.contains(r#""t":"entry""#), "{}", plan.body);
        live.committed(&plan);
        assert!(live.plan().is_none());
        live.append("plugin:a", "mark", json!(2)).unwrap();
        assert_eq!(live.plan().unwrap().body.lines().count(), 1);
    }

    #[test]
    fn a_change_to_a_logged_entry_is_written_as_a_record_of_its_value() {
        let mut live = session(1);
        live.set_state("plugin:a", "k", json!(1)).unwrap();
        live.append("plugin:a", "mark", json!("x".repeat(1000)))
            .unwrap();
        let plan = live.plan().unwrap();
        live.committed(&plan);
        live.set_state("plugin:a", "k", json!(2)).unwrap();
        let plan = live.plan().unwrap();
        assert!(plan.body.contains(r#""t":"state""#), "{}", plan.body);
        assert_eq!(plan.body.lines().count(), 1);
        assert!(
            plan.body.len() < 200,
            "the other entries are not copied: {}",
            plan.body
        );
        live.committed(&plan);
        assert!(live.plan().is_none());
    }

    #[test]
    fn a_value_written_again_while_its_entry_was_being_logged_is_not_lost() {
        let mut live = session(1);
        live.set_state("plugin:a", "k", json!(1)).unwrap();
        // The plan carries the entry, which `logged` does not count yet.
        let plan = live.plan().unwrap();
        live.set_state("plugin:a", "k", json!(2)).unwrap();
        live.committed(&plan);
        let next = live.plan().expect("the new value is still owed");
        assert!(next.body.contains(r#""t":"state""#), "{}", next.body);
        assert!(next.body.contains(r#""value":2"#), "{}", next.body);
        live.committed(&next);
        assert!(live.plan().is_none());
    }

    #[test]
    fn state_records_replay_to_the_last_value() {
        let mut live = session(1);
        let mut log = String::new();
        let mut write = |live: &mut LiveSession| {
            let plan = live.plan().unwrap();
            log.push_str(&plan.body);
            live.committed(&plan);
        };
        live.set_state("plugin:a", "k", json!(1)).unwrap();
        write(&mut live);
        for n in 2..6 {
            live.set_state("plugin:a", "k", json!(n)).unwrap();
            write(&mut live);
        }
        assert_eq!(log.lines().count(), 5, "{log}");
        let mut replayed = Vec::new();
        for line in log.lines() {
            let line: Value = serde_json::from_str(line).unwrap();
            match line["t"].as_str().unwrap() {
                "entry" => replayed.push(serde_json::from_value(line["e"].clone()).unwrap()),
                "state" => apply_state(
                    &mut replayed,
                    line["plugin"].as_str().unwrap(),
                    line["key"].as_str().unwrap(),
                    line["at_message"].as_u64().unwrap() as usize,
                    line["value"].clone(),
                ),
                other => panic!("{other}"),
            }
        }
        assert_eq!(replayed, live.entries());
    }

    #[test]
    fn a_change_to_an_entry_the_log_never_saw_needs_no_rewrite() {
        let mut live = session(1);
        live.set_state("plugin:a", "k", json!(1)).unwrap();
        live.set_state("plugin:a", "k", json!(2)).unwrap();
        let plan = live.plan().unwrap();
        assert!(plan.body.contains(r#""t":"entry""#), "{}", plan.body);
        assert!(plan.body.contains(r#""value":2"#), "{}", plan.body);
        assert_eq!(plan.body.lines().count(), 1);
    }

    #[test]
    fn a_cut_is_written_as_the_whole_list() {
        let mut live = session(1);
        live.append("plugin:a", "mark", json!(1)).unwrap();
        live.saw(3, None);
        live.append("plugin:a", "mark", json!(2)).unwrap();
        let plan = live.plan().unwrap();
        live.committed(&plan);
        live.truncate(2);
        let plan = live.plan().unwrap();
        assert!(plan.body.contains(r#""t":"entries""#), "{}", plan.body);
        live.committed(&plan);
        assert!(live.plan().is_none());
    }

    #[test]
    fn a_change_made_while_the_log_was_written_is_not_lost() {
        let mut live = session(1);
        live.append("plugin:a", "mark", json!(1)).unwrap();
        let plan = live.plan().unwrap();
        live.append("plugin:a", "mark", json!(2)).unwrap();
        live.committed(&plan);
        let next = live.plan().expect("the second entry is still owed");
        assert_eq!(next.body.lines().count(), 1);
        assert!(next.body.contains("2"), "{}", next.body);

        // A rewrite that lands after the plan keeps the next plan whole.
        let mut live = session(1);
        live.set_state("plugin:a", "k", json!(1)).unwrap();
        let first = live.plan().unwrap();
        live.committed(&first);
        live.set_state("plugin:a", "k", json!(2)).unwrap();
        let plan = live.plan().unwrap();
        live.truncate(0);
        live.committed(&plan);
        let next = live.plan().expect("the cut is still owed");
        assert!(next.body.contains(r#""t":"entries""#), "{}", next.body);
    }

    #[test]
    fn data_over_the_cap_is_refused() {
        let mut live = session(1);
        let big = json!("x".repeat(MAX_ENTRY_BYTES));
        assert!(matches!(
            live.append("plugin:a", "mark", big.clone()),
            Err(EntryError::TooLarge { .. })
        ));
        assert!(matches!(
            live.set_state("plugin:a", "k", big),
            Err(EntryError::TooLarge { .. })
        ));
        assert!(live.entries().is_empty());
    }

    #[test]
    fn the_count_is_capped_per_owner() {
        let mut live = session(1);
        for n in 0..MAX_ENTRIES {
            live.append("plugin:a", "mark", json!(n)).unwrap();
        }
        assert_eq!(
            live.append("plugin:a", "mark", json!(0)),
            Err(EntryError::TooMany)
        );
        assert_eq!(
            live.set_state("plugin:a", "k", json!(0)),
            Err(EntryError::TooMany)
        );
        live.append("plugin:b", "mark", json!(0)).unwrap();
        live.set_state("plugin:b", "k", json!(0)).unwrap();
        // A cut gives the room back.
        live.saw(0, None);
        live.append("plugin:a", "mark", json!(0)).unwrap();
    }

    #[test]
    fn a_value_replaced_at_the_cap_still_goes_in() {
        let mut live = session(1);
        live.set_state("plugin:a", "k", json!(0)).unwrap();
        for n in 1..MAX_ENTRIES {
            live.append("plugin:a", "mark", json!(n)).unwrap();
        }
        live.set_state("plugin:a", "k", json!(1)).unwrap();
        assert_eq!(value(&live, "k"), Some(json!(1)));
    }

    #[test]
    fn a_new_log_written_whole_leaves_what_came_during_the_write_owed() {
        let mut live = session(1);
        live.append("plugin:a", "mark", json!(1)).unwrap();
        let plan = live.whole_plan();
        assert!(plan.body.contains(r#""t":"entries""#), "{}", plan.body);
        live.append("plugin:a", "mark", json!(2)).unwrap();
        live.committed(&plan);
        let next = live.plan().expect("the second entry is owed");
        assert_eq!(next.body.lines().count(), 1);
        assert!(next.body.contains(r#""t":"entry""#), "{}", next.body);
        assert!(next.body.contains('2'), "{}", next.body);
    }

    #[test]
    fn restoring_puts_back_the_list_and_where_new_entries_are_anchored() {
        let mut live = session(4);
        live.append("plugin:a", "mark", json!(1)).unwrap();
        let list = live.entries().to_vec();
        live.saw(2, None);
        assert!(live.entries().is_empty());
        live.restore(list, 4);
        assert_eq!(live.messages(), 4);
        live.append("plugin:a", "mark", json!(2)).unwrap();
        let at: Vec<usize> = live.entries().iter().map(|e| e.at_message).collect();
        assert_eq!(at, [4, 4]);
    }
}
