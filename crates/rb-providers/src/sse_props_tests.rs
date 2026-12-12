//! Property tests for the server-sent-events decoder. The network cuts a body
//! into chunks anywhere, so what the decoder yields must not depend on where.

use crate::sse::{SseDecoder, SseEvent};
use proptest::prelude::*;

fn decode(chunks: &[&[u8]]) -> Result<Vec<SseEvent>, std::str::Utf8Error> {
    let mut decoder = SseDecoder::new();
    let mut events = Vec::new();
    for chunk in chunks {
        events.extend(decoder.feed(chunk)?);
    }
    events.extend(decoder.finish()?);
    Ok(events)
}

/// `bytes` cut at the given positions, taken modulo the length. Equal
/// positions make empty chunks, which a body can deliver too.
fn cut<'a>(bytes: &'a [u8], cuts: &[usize]) -> Vec<&'a [u8]> {
    let mut points: Vec<usize> = cuts.iter().map(|at| at % (bytes.len() + 1)).collect();
    points.sort_unstable();
    let mut chunks = Vec::with_capacity(points.len() + 1);
    let mut from = 0;
    for at in points {
        chunks.push(&bytes[from..at]);
        from = at;
    }
    chunks.push(&bytes[from..]);
    chunks
}

fn terminator() -> impl Strategy<Value = &'static str> {
    prop_oneof![Just("\n"), Just("\r"), Just("\r\n")]
}

/// One piece of a stream: field names, line ends, a byte-order mark, text in
/// every UTF-8 width and bytes that are not UTF-8 at all.
fn token() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        3 => Just(b"data: ".to_vec()),
        1 => Just(b"data:".to_vec()),
        2 => Just(b"event: ".to_vec()),
        1 => Just(b"id: 7".to_vec()),
        1 => Just(b": keep-alive".to_vec()),
        1 => Just(b"data".to_vec()),
        4 => Just(b"\n".to_vec()),
        2 => Just(b"\r".to_vec()),
        2 => Just(b"\r\n".to_vec()),
        1 => Just("\u{feff}".as_bytes().to_vec()),
        3 => "[a-z ]{0,6}".prop_map(String::into_bytes),
        2 => Just("é日🦀".as_bytes().to_vec()),
        1 => Just(vec![0xff]),
        1 => Just(vec![0xe6, 0x97]),
    ]
}

fn stream() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(token(), 0..40).prop_map(|tokens| tokens.concat())
}

/// One event as a server sends it, and as the decoder must hand it back.
#[derive(Clone, Debug)]
struct Sent {
    name: Option<String>,
    lines: Vec<String>,
}

fn sent() -> impl Strategy<Value = Sent> {
    (
        prop::option::of("[a-z]{1,8}"),
        prop::collection::vec("[ -~é日🦀]{0,10}", 1..4),
    )
        .prop_map(|(name, lines)| Sent { name, lines })
}

/// How a test writes a stream: line terminators taken from a list in turn,
/// and the space after the colon dropped where that loses nothing.
struct Wire<'a> {
    out: String,
    ends: std::iter::Cycle<std::slice::Iter<'a, &'static str>>,
    tight: bool,
}

impl Wire<'_> {
    fn end(&mut self) {
        let end = self.ends.next().expect("a non-empty list of line ends");
        self.out.push_str(end);
    }

    /// An empty line. After a line that ended in CR, an LF would join that
    /// CR into one CRLF and the empty line would vanish, so it takes a CR.
    fn blank(&mut self) {
        if self.out.ends_with('\r') {
            self.ends.next();
            self.out.push('\r');
        } else {
            self.end();
        }
    }

    fn field(&mut self, name: &str, value: &str) {
        let space = if self.tight && !value.starts_with(' ') {
            ""
        } else {
            " "
        };
        self.out.push_str(&format!("{name}:{space}{value}"));
        self.end();
    }
}

/// The wire form of `events`. `noise` puts a comment and an event with no
/// data between the events: the first is ignored and the second must not
/// leak its name onto the next one.
fn encode(events: &[Sent], ends: &[&'static str], tight: bool, noise: bool, bom: bool) -> String {
    let mut wire = Wire {
        out: if bom { "\u{feff}" } else { "" }.to_string(),
        ends: ends.iter().cycle(),
        tight,
    };
    for event in events {
        if noise {
            wire.out.push_str(": ping\n");
            wire.field("event", "dataless");
            wire.blank();
        }
        if let Some(name) = &event.name {
            wire.field("event", name);
        }
        for line in &event.lines {
            wire.field("data", line);
        }
        wire.blank();
    }
    wire.out
}

fn expected(events: &[Sent]) -> Vec<SseEvent> {
    events
        .iter()
        .map(|event| SseEvent {
            event: event.name.clone(),
            data: event.lines.join("\n"),
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Any cut of any bytes gives the events of the uncut body. Covers a CRLF
    /// split in two, a multibyte character split anywhere and an invalid
    /// sequence that a later chunk does not complete.
    #[test]
    fn chunking_never_changes_the_events(
        bytes in stream(),
        cuts in prop::collection::vec(any::<usize>(), 0..12),
    ) {
        let whole = decode(&[&bytes]);
        prop_assert_eq!(&decode(&cut(&bytes, &cuts)), &whole);
        let single: Vec<&[u8]> = bytes.chunks(1).collect();
        prop_assert_eq!(decode(&single), whole);
    }

    /// Events written the way a server writes them come back whole, in order,
    /// whatever the line ends and the chunking.
    #[test]
    fn well_formed_streams_round_trip(
        events in prop::collection::vec(sent(), 0..5),
        ends in prop::collection::vec(terminator(), 1..8),
        tight in any::<bool>(),
        noise in any::<bool>(),
        bom in any::<bool>(),
        cuts in prop::collection::vec(any::<usize>(), 0..12),
    ) {
        let wire = encode(&events, &ends, tight, noise, bom);
        prop_assert_eq!(decode(&cut(wire.as_bytes(), &cuts)), Ok(expected(&events)));
    }

    /// A body that closes before the blank line that ends its last event
    /// still delivers that event.
    #[test]
    fn a_missing_final_blank_line_still_delivers_the_last_event(
        events in prop::collection::vec(sent(), 1..4),
        end in terminator(),
        bare in any::<bool>(),
        cuts in prop::collection::vec(any::<usize>(), 0..12),
    ) {
        let mut wire = encode(&events, &[end], false, false, false);
        // Drop the blank line's terminator and, when `bare`, the last field
        // line's too, so the body stops mid-event or mid-line.
        let dropped = end.len() * (1 + usize::from(bare));
        wire.truncate(wire.len() - dropped);
        prop_assert_eq!(
            decode(&cut(wire.as_bytes(), &cuts)),
            Ok(expected(&events)),
        );
    }
}
