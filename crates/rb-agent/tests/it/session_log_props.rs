//! Property tests for the session log. A crash can cut the file anywhere, so
//! a log cut at any byte offset must still load every record that is whole.

use proptest::prelude::*;
use rb_agent::session::log::{log_meta, push_header, push_message, push_meta, push_reset, replay};
use rb_schema::session::SessionRecord;
use rb_schema::transcript::TranscriptMessage;
use serde_json::Value;

#[derive(Clone, Debug)]
enum Op {
    User { at: u64, text: String },
    Assistant { at: u64, text: String },
    Model(String),
    Reset { at: u64, texts: Vec<String> },
}

fn text() -> impl Strategy<Value = String> {
    "[a-zé日🦀 \"\\\\\n\t]{0,10}"
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..1000u64, text()).prop_map(|(at, text)| Op::User { at, text }),
        3 => (0..1000u64, text()).prop_map(|(at, text)| Op::Assistant { at, text }),
        1 => "[a-z]{1,6}".prop_map(Op::Model),
        1 => (0..1000u64, prop::collection::vec(text(), 0..3))
            .prop_map(|(at, texts)| Op::Reset { at, texts }),
    ]
}

/// What a reader must see after the records so far.
#[derive(Clone, Debug, PartialEq)]
struct State {
    messages: Vec<Value>,
    model_name: String,
    updated_at: u64,
}

fn json(message: &TranscriptMessage) -> Value {
    serde_json::to_value(message).expect("a message serializes")
}

/// The log of `ops` after a header, with the state after each record and the
/// byte offset where each record's JSON ends, before its newline. Index 0 is
/// the header.
fn write(ops: &[Op]) -> (Vec<u8>, Vec<(usize, State)>) {
    let mut record = SessionRecord::new("p", "m", "/work");
    record.id = "s1".to_string();
    record.updated_at = 10;
    let mut state = State {
        messages: Vec::new(),
        model_name: record.model_name.clone(),
        updated_at: 10,
    };
    let mut out = String::new();
    let mut records = Vec::new();
    let mut seal = |out: &str, state: &State| records.push((out.len() - 1, state.clone()));
    push_header(&mut out, &log_meta(&record));
    seal(&out, &state);
    for op in ops {
        match op {
            Op::User { at, text } | Op::Assistant { at, text } => {
                let message = if matches!(op, Op::User { .. }) {
                    TranscriptMessage::user_text(text.clone())
                } else {
                    TranscriptMessage::assistant_text(text.clone())
                };
                push_message(&mut out, *at, &message);
                state.messages.push(json(&message));
                state.updated_at = state.updated_at.max(*at);
            }
            Op::Model(name) => {
                record.model_name = name.clone();
                push_meta(&mut out, &log_meta(&record));
                state.model_name = name.clone();
            }
            Op::Reset { at, texts } => {
                let messages: Vec<_> = texts
                    .iter()
                    .map(|text| TranscriptMessage::assistant_text(text.clone()))
                    .collect();
                push_reset(&mut out, *at, &messages);
                state.messages = messages.iter().map(json).collect();
                state.updated_at = state.updated_at.max(*at);
            }
        }
        seal(&out, &state);
    }
    (out.into_bytes(), records)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// Cut the file at every byte offset. The session loads as of the last
    /// record that is whole, and says whether a torn line was skipped.
    #[test]
    fn a_log_cut_anywhere_loads_every_whole_record(
        ops in prop::collection::vec(op(), 0..8),
    ) {
        let (bytes, records) = write(&ops);
        for cut in 0..=bytes.len() {
            let replayed = replay("s1", &bytes[..cut]);
            // A record is whole once its JSON closes, newline or not.
            let whole = records.iter().take_while(|(end, _)| *end <= cut).count();
            let Some(index) = whole.checked_sub(1) else {
                prop_assert!(replayed.is_err(), "cut at {cut}: no header, yet a session loaded");
                continue;
            };
            let replayed = replayed.expect("a log with its header loads");
            let state = &records[index].1;
            prop_assert_eq!(
                &replayed.record.messages.iter().map(json).collect::<Vec<_>>(),
                &state.messages,
                "cut at {} of {}", cut, bytes.len()
            );
            prop_assert_eq!(&replayed.record.model_name, &state.model_name);
            prop_assert_eq!(replayed.record.updated_at, state.updated_at);
            // The next record, when there is one, starts after the newline
            // that ends this one. Bytes of it that arrived make one torn line.
            let torn = cut > records[index].0 + 1;
            prop_assert_eq!(replayed.bad_lines, usize::from(torn), "cut at {}", cut);
            prop_assert_eq!(replayed.needs_newline, bytes[cut - 1] != b'\n');
        }
    }
}
