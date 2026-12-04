//! The on-disk session log: one JSON record per line, appended as the
//! session grows.
//!
//! ```text
//! {"t":"header","v":3,"meta":{...}}        first line: the record minus messages
//! {"t":"msg","at":1760000000,"m":{...}}    one transcript message
//! {"t":"meta","meta":{...}}                the non-message fields changed
//! {"t":"title","title":"...","source":"user"}  the session was named
//! {"t":"mode","mode":"plan"}          the selected permission mode
//! {"t":"reset","at":1760000000,"messages":[...]}  the transcript was rewritten
//! {"t":"entry","e":{...}}                  a plugin entry was added at the end
//! {"t":"state","plugin":"..","key":"..","at_message":3,"value":..}  a state value was written again
//! {"t":"entries","entries":[...]}          the plugin entries, whole (a rewind cut them)
//! {"t":"prompt","prompt":{...}}            the system prompt was assembled
//! {"t":"owner_input","i":{...}}            a user input was admitted
//! {"t":"owner_inputs","inputs":[...]}      the admitted inputs, whole (a rewind cut them)
//! ```
//!
//! Nothing is rewritten in place. A transcript that changes anywhere but at
//! its end (a resume that repairs an open tool call, a compaction) appends a
//! `reset` carrying the whole new transcript, and the old records stay in
//! the file above it. Replay applies records in order.
//!
//! The plugin entries (`SessionRecord::entries`) are kept out of the meta
//! records, which the store rewrites whole whenever a field changes: a plugin
//! that writes on every turn would otherwise copy its whole history into the
//! log each time. They have records of their own (see `entries.rs`). A build
//! from before them skips those records and loads the session without the
//! entries, which is all they mean to it.
//!
//! The prompt snapshot (`SessionRecord::prompt`) is kept out of the meta for
//! the same reason: it is tens of kilobytes and changes only when the prompt
//! is assembled. A build from before it skips the record and assembles the
//! prompt afresh.
//!
//! The admitted user inputs (`SessionRecord::owner_inputs`) are written whole
//! in the header and kept out of the meta records afterwards: they hold every
//! user message again, and a meta record is written after each reply, so the
//! log would grow with replies times turns. Each new input has a record of its
//! own. A meta record from an earlier build still carries the list, and replay
//! takes it. A build from before the owner-input records skips them, and
//! reads a later meta record as one that holds no inputs, so a log that grew
//! under this build should not be reopened by an older one.
//!
//! A crash can leave a partial last line. Replay skips any line that does
//! not parse, so the session loads as of its last complete record. Records
//! with an unknown `t` are skipped too, so a later version can add kinds.
//!
//! The header's `v` is [`SESSION_FORMAT_VERSION`] when the log was made. A
//! log made by a later version is refused: a record kind this build skips
//! may be one that changes what the session means. Earlier versions replay:
//! a title record of version 2 has no `source` and was the user's.

use crate::session::SessionRecord;
use anyhow::{Result, anyhow};
use rb_schema::SESSION_FORMAT_VERSION;
use rb_schema::prompt::PromptSnapshot;
use rb_schema::session::{OwnerInput, PluginEntry, SessionTitle, TitleSource};
use rb_schema::transcript::TranscriptMessage;
use rb_schema::usage::ResponseSpend;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum LineOut<'a> {
    Header {
        v: u32,
        meta: &'a Value,
    },
    Msg {
        at: u64,
        m: &'a TranscriptMessage,
    },
    Meta {
        meta: &'a Value,
    },
    Title {
        title: &'a str,
        source: TitleSource,
    },
    Mode {
        mode: &'a str,
    },
    Reset {
        at: u64,
        messages: &'a [TranscriptMessage],
    },
    Entry {
        e: &'a PluginEntry,
    },
    State {
        plugin: &'a str,
        key: &'a str,
        at_message: usize,
        value: &'a Value,
    },
    Entries {
        entries: &'a [PluginEntry],
    },
    Prompt {
        prompt: &'a PromptSnapshot,
    },
    OwnerInput {
        i: &'a OwnerInput,
    },
    OwnerInputs {
        inputs: &'a [OwnerInput],
    },
    Spend {
        s: &'a ResponseSpend,
    },
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum LineIn {
    Header {
        #[serde(default)]
        v: u32,
        meta: Value,
    },
    Msg {
        #[serde(default)]
        at: u64,
        m: TranscriptMessage,
    },
    Meta {
        meta: Value,
    },
    Title {
        title: String,
        #[serde(default)]
        source: TitleSource,
    },
    Mode {
        mode: String,
    },
    Reset {
        #[serde(default)]
        at: u64,
        messages: Vec<TranscriptMessage>,
    },
    Entry {
        e: PluginEntry,
    },
    State {
        plugin: String,
        key: String,
        at_message: usize,
        value: Value,
    },
    Entries {
        entries: Vec<PluginEntry>,
    },
    Prompt {
        prompt: Box<PromptSnapshot>,
    },
    OwnerInput {
        i: OwnerInput,
    },
    OwnerInputs {
        inputs: Vec<OwnerInput>,
    },
    Spend {
        s: ResponseSpend,
    },
    #[serde(other)]
    Unknown,
}

/// Append one record, with its newline, to `out`.
fn push(out: &mut String, line: &LineOut<'_>) {
    // These types serialize without error: no maps with non-string keys.
    if let Ok(json) = serde_json::to_string(line) {
        out.push_str(&json);
        out.push('\n');
    }
}

pub fn push_header(out: &mut String, meta: &Value) {
    push(
        out,
        &LineOut::Header {
            v: SESSION_FORMAT_VERSION,
            meta,
        },
    );
}

pub fn push_message(out: &mut String, at: u64, message: &TranscriptMessage) {
    push(out, &LineOut::Msg { at, m: message });
}

pub fn push_meta(out: &mut String, meta: &Value) {
    push(out, &LineOut::Meta { meta });
}

pub fn push_mode(out: &mut String, mode: &str) {
    push(out, &LineOut::Mode { mode });
}

pub fn push_title(out: &mut String, title: &SessionTitle) {
    push(
        out,
        &LineOut::Title {
            title: &title.text,
            source: title.source,
        },
    );
}

pub fn push_reset(out: &mut String, at: u64, messages: &[TranscriptMessage]) {
    push(out, &LineOut::Reset { at, messages });
}

pub fn push_entry(out: &mut String, entry: &PluginEntry) {
    push(out, &LineOut::Entry { e: entry });
}

/// A state entry's value again, for an entry the log already holds. Replay
/// puts it in the entry of the same plugin, key and message, so the log
/// grows by the one value and not by the list. Nothing is written for an
/// entry that is not a state entry.
pub fn push_state(out: &mut String, entry: &PluginEntry) {
    let key = entry.data.get("key").and_then(Value::as_str);
    let (Some(key), Some(value)) = (key, entry.data.get("value")) else {
        return;
    };
    push(
        out,
        &LineOut::State {
            plugin: &entry.plugin,
            key,
            at_message: entry.at_message,
            value,
        },
    );
}

/// The whole list of plugin entries, in place of any before it.
pub fn push_entries(out: &mut String, entries: &[PluginEntry]) {
    push(out, &LineOut::Entries { entries });
}

/// The prompt the session assembled.
pub fn push_prompt(out: &mut String, prompt: &PromptSnapshot) {
    push(out, &LineOut::Prompt { prompt });
}

/// One admitted user input, added to the ones the log holds.
pub fn push_owner_input(out: &mut String, input: &OwnerInput) {
    push(out, &LineOut::OwnerInput { i: input });
}

/// The whole list of admitted user inputs, in place of any before it.
pub fn push_owner_inputs(out: &mut String, inputs: &[OwnerInput]) {
    push(out, &LineOut::OwnerInputs { inputs });
}

/// One response the session paid for, added at the end of the ledger.
pub fn push_spend(out: &mut String, spend: &ResponseSpend) {
    push(out, &LineOut::Spend { s: spend });
}

/// The meta the log stores for `record`. The title, the plugin entries, the
/// prompt and the spend ledger are left out: each has its own records.
pub fn log_meta(record: &SessionRecord) -> Value {
    let mut meta = record.meta_json();
    if let Some(object) = meta.as_object_mut() {
        object.remove("permission_mode");
        object.remove("title");
        object.remove("entries");
        object.remove("prompt");
        object.remove("spend");
    }
    meta
}

/// The working directory a log's header names: `Some(None)` when the header
/// names none, `None` when there is no readable header. Reads only the
/// lines before the header, so it costs nothing on a long log.
pub fn header_working_dir(bytes: &[u8]) -> Option<Option<String>> {
    for raw in bytes.split(|&b| b == b'\n') {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Ok(LineIn::Header { meta, .. }) = serde_json::from_slice::<LineIn>(raw) {
            let dir = meta.get("working_dir").and_then(Value::as_str);
            return Some(dir.map(str::to_string));
        }
        // The header is the first record. Anything else first means none.
        return None;
    }
    None
}

/// A session as read back from its log.
pub struct Replayed {
    pub record: SessionRecord,
    /// Lines that did not parse and were skipped.
    pub bad_lines: usize,
    /// The file does not end in a newline, so the next append must start
    /// with one or it would glue itself to the partial last line.
    pub needs_newline: bool,
}

/// Rebuild a session from the bytes of its log. `id` is the file's name and
/// wins over the id in the header.
pub fn replay(id: &str, bytes: &[u8]) -> Result<Replayed> {
    let mut record: Option<SessionRecord> = None;
    let mut title: Option<SessionTitle> = None;
    let mut mode: Option<String> = None;
    let mut entries: Vec<PluginEntry> = Vec::new();
    let mut prompt: Option<PromptSnapshot> = None;
    let mut owner_inputs: Vec<OwnerInput> = Vec::new();
    let mut spend: Vec<ResponseSpend> = Vec::new();
    let mut updated_at = 0u64;
    let mut bad_lines = 0usize;

    for raw in bytes.split(|&b| b == b'\n') {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(line) = serde_json::from_slice::<LineIn>(raw) else {
            bad_lines += 1;
            continue;
        };
        match (line, record.as_mut()) {
            (LineIn::Header { v, meta }, None) => {
                if v > SESSION_FORMAT_VERSION {
                    return Err(anyhow!(
                        "the session log is version {v}, written by a newer rustbucket. \
                         This one reads up to version {SESSION_FORMAT_VERSION}"
                    ));
                }
                let parsed: SessionRecord = serde_json::from_value(meta)
                    .map_err(|e| anyhow!("session header is not readable: {e}"))?;
                updated_at = parsed.updated_at;
                mode = parsed.permission_mode.clone();
                owner_inputs = parsed.owner_inputs.clone();
                record = Some(parsed);
            }
            // A header after the first would be a second session glued on.
            (LineIn::Header { .. }, Some(_)) => bad_lines += 1,
            // Anything before the header has nothing to apply to.
            (_, None) => bad_lines += 1,
            (LineIn::Msg { at, m }, Some(rec)) => {
                rec.messages.push(m);
                updated_at = updated_at.max(at);
            }
            (LineIn::Meta { meta }, Some(rec)) => {
                let legacy_mode = meta.get("permission_mode").cloned();
                // Only a meta record from before the inputs had their own
                // records carries them.
                let has_inputs = meta.get("owner_inputs").is_some();
                match serde_json::from_value::<SessionRecord>(meta) {
                    Ok(parsed) => {
                        // Older logs kept the selection in meta. New meta records
                        // omit it, so a later transcript save cannot undo a mode line.
                        if let Some(value) = legacy_mode {
                            mode = serde_json::from_value(value).unwrap_or(None);
                        }
                        let messages = std::mem::take(&mut rec.messages);
                        if has_inputs {
                            owner_inputs = parsed.owner_inputs.clone();
                        }
                        updated_at = updated_at.max(parsed.updated_at);
                        *rec = parsed;
                        rec.messages = messages;
                    }
                    Err(_) => bad_lines += 1,
                }
            }
            (
                LineIn::Title {
                    title: text,
                    source,
                },
                Some(_),
            ) => title = Some(SessionTitle { text, source }),
            (LineIn::Mode { mode: chosen }, Some(_)) => mode = Some(chosen),
            (LineIn::Reset { at, messages }, Some(rec)) => {
                rec.messages = messages;
                updated_at = updated_at.max(at);
            }
            (LineIn::Entry { e }, Some(_)) => entries.push(e),
            (
                LineIn::State {
                    plugin,
                    key,
                    at_message,
                    value,
                },
                Some(_),
            ) => {
                crate::session::entries::apply_state(&mut entries, &plugin, &key, at_message, value)
            }
            (LineIn::Entries { entries: whole }, Some(_)) => entries = whole,
            (LineIn::Prompt { prompt: snapshot }, Some(_)) => prompt = Some(*snapshot),
            (LineIn::OwnerInput { i }, Some(_)) => owner_inputs.push(i),
            (LineIn::OwnerInputs { inputs }, Some(_)) => owner_inputs = inputs,
            (LineIn::Spend { s }, Some(_)) => spend.push(s),
            (LineIn::Unknown, Some(_)) => {}
        }
    }

    let mut record = record.ok_or_else(|| anyhow!("session log has no header"))?;
    record.id = id.to_string();
    record.updated_at = updated_at;
    record.title = title;
    record.permission_mode = mode;
    record.entries = entries;
    record.prompt = prompt;
    record.owner_inputs = owner_inputs;
    record.spend = spend;
    Ok(Replayed {
        record,
        bad_lines,
        needs_newline: bytes.last().is_some_and(|&b| b != b'\n'),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(n: usize) -> SessionRecord {
        let mut record = SessionRecord::new("p", "m", "/work");
        record.id = "s1".to_string();
        record.updated_at = 10;
        for i in 0..n {
            record
                .messages
                .push(TranscriptMessage::user_text(format!("message {i}")));
        }
        record
    }

    fn log_of(record: &SessionRecord) -> String {
        let mut out = String::new();
        push_header(&mut out, &log_meta(record));
        for message in &record.messages {
            push_message(&mut out, record.updated_at, message);
        }
        out
    }

    #[test]
    fn meta_leaves_out_messages_and_title() {
        let mut rec = record(3);
        rec.title = Some(SessionTitle::user("named"));
        let meta = log_meta(&rec);
        assert!(meta.get("messages").is_none());
        assert!(meta.get("title").is_none());
        assert_eq!(meta["id"], "s1");
        // The record serializes normally again afterwards.
        let full = serde_json::to_value(&rec).unwrap();
        assert_eq!(full["messages"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn replay_round_trips_a_log() {
        let rec = record(4);
        let replayed = replay("s1", log_of(&rec).as_bytes()).unwrap();
        assert_eq!(replayed.bad_lines, 0);
        assert!(!replayed.needs_newline);
        assert_eq!(replayed.record.messages.len(), 4);
        assert_eq!(replayed.record.messages[2].id, rec.messages[2].id);
        assert_eq!(replayed.record.working_dir.as_deref(), Some("/work"));
    }

    #[test]
    fn a_torn_last_line_is_skipped() {
        let rec = record(3);
        let mut log = log_of(&rec);
        let cut = log.len() - 25;
        log.truncate(cut);
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.record.messages.len(), 2);
        assert_eq!(replayed.bad_lines, 1);
        assert!(replayed.needs_newline);
    }

    #[test]
    fn a_complete_last_record_without_its_newline_still_counts() {
        let rec = record(2);
        let mut log = log_of(&rec);
        log.pop();
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.record.messages.len(), 2);
        assert!(replayed.needs_newline);
    }

    #[test]
    fn a_corrupt_middle_line_is_skipped_and_counted() {
        let rec = record(3);
        let log = log_of(&rec);
        let mut lines: Vec<&str> = log.lines().collect();
        lines[2] = "{not json";
        let replayed = replay("s1", lines.join("\n").as_bytes()).unwrap();
        assert_eq!(replayed.record.messages.len(), 2);
        assert_eq!(replayed.bad_lines, 1);
    }

    #[test]
    fn reset_replaces_the_transcript() {
        let rec = record(3);
        let mut log = log_of(&rec);
        let replacement = vec![TranscriptMessage::assistant_text("summary")];
        push_reset(&mut log, 99, &replacement);
        push_message(&mut log, 100, &TranscriptMessage::user_text("next"));
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.record.messages.len(), 2);
        assert_eq!(replayed.record.updated_at, 100);
    }

    #[test]
    fn meta_and_title_records_update_the_session() {
        let mut rec = record(1);
        let mut log = log_of(&rec);
        rec.model_name = "other".to_string();
        rec.last_context_tokens = 42;
        rec.updated_at += 5;
        push_meta(&mut log, &log_meta(&rec));
        push_title(&mut log, &SessionTitle::user("first name"));
        push_title(&mut log, &SessionTitle::auto("second name"));
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.record.model_name, "other");
        assert_eq!(replayed.record.last_context_tokens, 42);
        assert_eq!(replayed.record.messages.len(), 1);
        assert_eq!(
            replayed.record.title,
            Some(SessionTitle::auto("second name"))
        );
        assert_eq!(replayed.record.updated_at, rec.updated_at);
    }

    #[test]
    fn user_inputs_come_from_the_header_the_records_and_an_old_meta() {
        let input = |id: &str| OwnerInput {
            message_id: id.to_string(),
            text: format!("text {id}"),
        };
        let mut rec = record(1);
        rec.owner_inputs = vec![input("a")];
        let mut log = log_of(&rec);
        // A meta record of this build leaves the inputs out and keeps them.
        let mut meta = log_meta(&rec);
        meta.as_object_mut().unwrap().remove("owner_inputs");
        meta["last_context_tokens"] = 7.into();
        push_meta(&mut log, &meta);
        push_owner_input(&mut log, &input("b"));
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.record.last_context_tokens, 7);
        assert_eq!(replayed.record.owner_inputs, vec![input("a"), input("b")]);
        // A whole list replaces what came before.
        push_owner_inputs(&mut log, &[input("c")]);
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.record.owner_inputs, vec![input("c")]);
        // A meta record of an older build carries the list and replaces it.
        rec.owner_inputs = vec![input("x"), input("y")];
        push_meta(&mut log, &log_meta(&rec));
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.record.owner_inputs, vec![input("x"), input("y")]);
    }

    #[test]
    fn unknown_record_kinds_are_ignored() {
        let rec = record(1);
        let mut log = log_of(&rec);
        log.push_str("{\"t\":\"from_the_future\",\"x\":1}\n");
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.bad_lines, 0);
        assert_eq!(replayed.record.messages.len(), 1);
    }

    #[test]
    fn the_file_name_wins_over_the_header_id() {
        let rec = record(1);
        let replayed = replay("renamed", log_of(&rec).as_bytes()).unwrap();
        assert_eq!(replayed.record.id, "renamed");
    }

    #[test]
    fn a_log_without_a_header_is_an_error() {
        assert!(replay("s1", b"").is_err());
        let mut out = String::new();
        push_message(&mut out, 1, &TranscriptMessage::user_text("x"));
        assert!(replay("s1", out.as_bytes()).is_err());
    }

    /// A log written by the current format: a header, messages (one of them
    /// a compaction boundary), a meta, two titles and a reset. It replays to
    /// the record in `log_v2.expected.json`. Any change to the format, or to
    /// a default of the record it carries, breaks it.
    #[test]
    fn a_version_2_log_replays_to_the_pinned_record() {
        let log = include_str!("testdata/log_v2.jsonl");
        let expected: Value =
            serde_json::from_str(include_str!("testdata/log_v2.expected.json")).unwrap();
        let replayed = replay("log-v2-session", log.as_bytes()).unwrap();
        assert_eq!(replayed.bad_lines, 0);
        assert!(!replayed.needs_newline);
        assert_eq!(serde_json::to_value(&replayed.record).unwrap(), expected);
    }

    /// The same log under version 3: a title record that names its source.
    #[test]
    fn a_version_3_log_replays_to_the_pinned_record() {
        let log = include_str!("testdata/log_v3.jsonl");
        let expected: Value =
            serde_json::from_str(include_str!("testdata/log_v3.expected.json")).unwrap();
        let replayed = replay("log-v3-session", log.as_bytes()).unwrap();
        assert_eq!(replayed.bad_lines, 0);
        assert_eq!(serde_json::to_value(&replayed.record).unwrap(), expected);
    }

    #[test]
    fn a_new_header_carries_the_format_version() {
        let log = log_of(&record(1));
        let header: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(header["v"], SESSION_FORMAT_VERSION);
    }

    #[test]
    fn a_log_from_a_newer_version_is_refused() {
        let log = log_of(&record(1)).replacen(
            &format!("\"v\":{SESSION_FORMAT_VERSION}"),
            &format!("\"v\":{}", SESSION_FORMAT_VERSION + 1),
            1,
        );
        let err = replay("s1", log.as_bytes()).err().expect("refused");
        assert!(err.to_string().contains("newer"), "{err}");
    }

    #[test]
    fn a_title_record_of_version_2_was_the_users() {
        let mut log = log_of(&record(1));
        log.push_str("{\"t\":\"title\",\"title\":\"old name\"}\n");
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.record.title, Some(SessionTitle::user("old name")));
    }

    #[test]
    fn the_header_names_the_working_directory_without_a_replay() {
        let log = log_of(&record(3));
        assert_eq!(
            header_working_dir(log.as_bytes()),
            Some(Some("/work".to_string()))
        );
        let mut no_dir = record(1);
        no_dir.working_dir = None;
        assert_eq!(header_working_dir(log_of(&no_dir).as_bytes()), Some(None));
        assert_eq!(header_working_dir(b"garbage\n"), None);
        assert_eq!(header_working_dir(b""), None);
    }
    fn entry(kind: &str, at: usize) -> PluginEntry {
        PluginEntry {
            plugin: "plugin:a".to_string(),
            kind: kind.to_string(),
            at_message: at,
            data: serde_json::json!({ "at": at }),
        }
    }

    #[test]
    fn meta_leaves_out_the_plugin_entries() {
        let mut rec = record(1);
        rec.entries.push(entry("mark", 1));
        assert!(log_meta(&rec).get("entries").is_none());
    }

    #[test]
    fn entry_records_replay_in_order_and_a_whole_list_replaces_them() {
        let mut log = log_of(&record(2));
        push_entry(&mut log, &entry("a", 1));
        push_entry(&mut log, &entry("b", 2));
        let replayed = replay("s1", log.as_bytes()).unwrap();
        let kinds: Vec<_> = replayed
            .record
            .entries
            .iter()
            .map(|e| &e.kind[..])
            .collect();
        assert_eq!(kinds, ["a", "b"]);

        push_entries(&mut log, &[entry("c", 1)]);
        push_entry(&mut log, &entry("d", 2));
        let replayed = replay("s1", log.as_bytes()).unwrap();
        let kinds: Vec<_> = replayed
            .record
            .entries
            .iter()
            .map(|e| &e.kind[..])
            .collect();
        assert_eq!(kinds, ["c", "d"]);
        assert_eq!(replayed.bad_lines, 0);
    }

    #[test]
    fn a_meta_record_does_not_clear_the_plugin_entries() {
        let rec = record(1);
        let mut log = log_of(&rec);
        push_entry(&mut log, &entry("a", 1));
        push_meta(&mut log, &log_meta(&rec));
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.record.entries.len(), 1);
    }

    fn state_entry(key: &str, at: usize, value: Value) -> PluginEntry {
        PluginEntry {
            plugin: "plugin:a".to_string(),
            kind: rb_schema::session::STATE_ENTRY_KIND.to_string(),
            at_message: at,
            data: serde_json::json!({ "key": key, "value": value }),
        }
    }

    #[test]
    fn a_state_record_replaces_the_value_written_for_that_message() {
        let mut log = log_of(&record(3));
        push_entry(&mut log, &state_entry("k", 1, serde_json::json!(1)));
        push_entry(&mut log, &state_entry("k", 2, serde_json::json!("two")));
        push_state(&mut log, &state_entry("k", 1, serde_json::json!(10)));
        push_state(&mut log, &state_entry("k", 1, serde_json::json!(11)));
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.bad_lines, 0);
        let values: Vec<_> = replayed
            .record
            .entries
            .iter()
            .map(|e| (e.at_message, e.data["value"].clone()))
            .collect();
        assert_eq!(
            values,
            [(1, serde_json::json!(11)), (2, serde_json::json!("two"))]
        );
    }

    #[test]
    fn a_state_record_for_an_entry_the_log_lacks_adds_it() {
        let mut log = log_of(&record(1));
        push_state(&mut log, &state_entry("k", 1, serde_json::json!(5)));
        let replayed = replay("s1", log.as_bytes()).unwrap();
        assert_eq!(replayed.record.entries.len(), 1);
        assert_eq!(replayed.record.entries[0].data["value"], 5);
    }

    #[test]
    fn a_state_record_is_written_for_a_state_entry_only() {
        let mut out = String::new();
        push_state(&mut out, &entry("mark", 1));
        assert!(out.is_empty(), "{out}");
    }
}
