//! What a connection's writer puts on the socket for the frames waiting for
//! it: every line already queued goes out in one write, and a run of deltas
//! of one block becomes one event.
//!
//! A writer that keeps up takes one frame at a time and writes its line as
//! the bus made it. One that fell behind (a burst of deltas from a fast model,
//! a client slow to read) finds many queued. Writing them one by one costs a
//! syscall each and sends the client thousands of tiny events to decode. So
//! the writer gathers what is waiting, and a run of text, thinking or tool
//! input deltas of the same block is joined into one delta whose `seq` is the
//! run's last. The stream says `seq` rises by at least one per event, so a
//! client that resumes after the joined delta's `seq` misses nothing, and
//! the bus keeps the deltas apart for every other writer and for replay.

use rb_engine::bus::Frame;
use rb_ipc::ServerMessage;
use rb_ipc::stream::{Event, SessionEvent};
use std::sync::Arc;

/// Lines past this many queued bytes wait for the next write.
pub(crate) const GATHER_BYTES: usize = 256 * 1024;

/// A line this long goes to the socket by itself, never copied.
pub(crate) const OWN_WRITE: usize = 64 * 1024;

/// A joined delta carries at most about this much text.
const JOINED_TEXT: usize = 64 * 1024;

/// One line to write: a frame's own, or a joined delta made here.
pub(crate) enum Line<'a> {
    Frame(&'a [u8]),
    Joined(Vec<u8>),
}

impl Line<'_> {
    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Line::Frame(line) => line,
            Line::Joined(line) => line,
        }
    }
}

/// The lines that stand for `frames`, in order, each within `limit` bytes
/// before its newline. An error names a frame with no line or one past the
/// bound: the connection cannot go on past it.
pub(crate) fn lines(frames: &[Arc<Frame>], limit: usize) -> Result<Vec<Line<'_>>, String> {
    let mut lines = Vec::with_capacity(frames.len());
    let mut start = 0;
    while start < frames.len() {
        let end = run_end(frames, start);
        if end - start > 1
            && let Some(line) = joined(&frames[start..end], limit)
        {
            lines.push(Line::Joined(line));
        } else {
            for frame in &frames[start..end] {
                lines.push(Line::Frame(own_line(frame, limit)?));
            }
        }
        start = end;
    }
    Ok(lines)
}

fn own_line(frame: &Frame, limit: usize) -> Result<&[u8], String> {
    let line = frame.line().map_err(str::to_string)?;
    if line.len().saturating_sub(1) > limit {
        return Err(format!(
            "a reply frame of {} bytes exceeds the bound",
            line.len()
        ));
    }
    Ok(line)
}

/// The end of the run of joinable deltas that starts at `start`: one past
/// `start` when the frame there starts none.
fn run_end(frames: &[Arc<Frame>], start: usize) -> usize {
    let Some(first) = stream_event(&frames[start]) else {
        return start + 1;
    };
    let mut text = delta_len(&first.event);
    let mut end = start + 1;
    while end < frames.len() && text < JOINED_TEXT {
        match stream_event(&frames[end]) {
            Some(next) if joinable(first, next) => text += delta_len(&next.event),
            _ => break,
        }
        end += 1;
    }
    end
}

fn stream_event(frame: &Frame) -> Option<&SessionEvent> {
    match frame.message().as_ref() {
        ServerMessage::Event(event) => Some(event),
        _ => None,
    }
}

/// Whether `next` goes on the block `first` streams: the same stream, the
/// same turn and the same kind of delta (of the same call, for tool input).
fn joinable(first: &SessionEvent, next: &SessionEvent) -> bool {
    if next.wire.sid != first.wire.sid || !next.wire.same_turn {
        return false;
    }
    match (&first.event, &next.event) {
        (Event::TextDelta { .. }, Event::TextDelta { .. })
        | (Event::ThinkingDelta { .. }, Event::ThinkingDelta { .. }) => true,
        (Event::ToolUseDelta { id, .. }, Event::ToolUseDelta { id: next, .. }) => id == next,
        _ => false,
    }
}

fn delta_len(event: &Event) -> usize {
    match event {
        Event::TextDelta { text } | Event::ThinkingDelta { text } => text.len(),
        Event::ToolUseDelta { partial_json, .. } => partial_json.len(),
        _ => 0,
    }
}

/// The line of one delta that carries what the run of `frames` does, or
/// `None` when it would not fit `limit`: the frames then go out as they are.
fn joined(frames: &[Arc<Frame>], limit: usize) -> Option<Vec<u8>> {
    let mut events = frames.iter().filter_map(|frame| stream_event(frame));
    let mut joined = events.next()?.clone();
    for next in events {
        match (&mut joined.event, &next.event) {
            (Event::TextDelta { text }, Event::TextDelta { text: more })
            | (Event::ThinkingDelta { text }, Event::ThinkingDelta { text: more }) => {
                text.push_str(more)
            }
            (
                Event::ToolUseDelta { partial_json, .. },
                Event::ToolUseDelta {
                    partial_json: more, ..
                },
            ) => partial_json.push_str(more),
            _ => return None,
        }
        joined.seq = next.seq;
    }
    rb_ipc::encode_frame(&ServerMessage::Event(joined), limit).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_ipc::ServerEvent;
    use rb_ipc::stream::{Resolver, Wire};

    fn event(seq: u64, sid: u32, same_turn: bool, event: Event) -> Arc<Frame> {
        Frame::new(ServerMessage::Event(SessionEvent {
            v: rb_ipc::EVENT_VERSION,
            seq,
            ts: None,
            session_id: format!("s{sid}"),
            turn_id: Some("t1".into()),
            parent_tool_use_id: None,
            event,
            wire: Wire { sid, same_turn },
        }))
    }

    fn text(seq: u64, sid: u32, text: &str) -> Arc<Frame> {
        event(seq, sid, true, Event::TextDelta { text: text.into() })
    }

    fn header(sid: u32) -> rb_ipc::stream::StreamHeader {
        rb_ipc::stream::StreamHeader {
            sid,
            v: rb_ipc::EVENT_VERSION,
            session_id: format!("s{sid}"),
            parent_tool_use_id: None,
            turn_id: Some("t1".into()),
        }
    }

    /// What a client reads from the lines: each stream event, resolved.
    fn read(lines: &[Line<'_>]) -> Vec<(u64, String, Event)> {
        let mut resolver = Resolver::default();
        resolver.header(header(1));
        resolver.header(header(2));
        lines
            .iter()
            .map(|line| {
                let line = std::str::from_utf8(line.bytes()).unwrap().trim_end();
                let Some(ServerMessage::Event(event)) =
                    resolver.read(rb_ipc::decode_line(line).unwrap())
                else {
                    panic!("not a stream event: {line}");
                };
                (event.seq, event.session_id, event.event)
            })
            .collect()
    }

    fn texts(read: &[(u64, String, Event)]) -> Vec<(u64, &str, &str)> {
        read.iter()
            .map(|(seq, session, event)| match event {
                Event::TextDelta { text } => (*seq, session.as_str(), text.as_str()),
                other => (*seq, session.as_str(), event_kind(other)),
            })
            .collect()
    }

    fn event_kind(event: &Event) -> &'static str {
        match event {
            Event::ThinkingDelta { .. } => "thinking",
            Event::AssistantStart => "start",
            _ => "other",
        }
    }

    #[test]
    fn a_run_of_one_blocks_deltas_is_one_event_with_the_last_seq() {
        let frames = [
            event(1, 1, false, Event::AssistantStart),
            text(2, 1, "a"),
            text(3, 1, "b"),
            text(4, 1, "c"),
            event(5, 1, true, Event::ThinkingDelta { text: "x".into() }),
            text(6, 1, "d"),
        ];
        let lines = lines(&frames, rb_ipc::MAX_FRAME_BYTES).unwrap();
        assert_eq!(
            texts(&read(&lines)),
            [
                (1, "s1", "start"),
                (4, "s1", "abc"),
                (5, "s1", "thinking"),
                (6, "s1", "d"),
            ]
        );
        // A frame that joins nothing goes out as the bus made it.
        assert!(matches!(lines[0], Line::Frame(_)));
        assert!(matches!(lines[3], Line::Frame(_)));
    }

    #[test]
    fn deltas_of_another_stream_turn_or_call_stay_apart() {
        let frames = [
            text(1, 1, "a"),
            text(2, 2, "b"),
            text(3, 1, "c"),
            // The turn changed: the delta names it, and starts a run.
            event(4, 1, false, Event::TextDelta { text: "d".into() }),
            text(5, 1, "e"),
        ];
        let seen = read(&lines(&frames, rb_ipc::MAX_FRAME_BYTES).unwrap());
        assert_eq!(
            texts(&seen),
            [
                (1, "s1", "a"),
                (2, "s2", "b"),
                (3, "s1", "c"),
                (5, "s1", "de")
            ]
        );

        let input = |seq, id: &str, json: &str| {
            event(
                seq,
                1,
                true,
                Event::ToolUseDelta {
                    id: id.into(),
                    partial_json: json.into(),
                },
            )
        };
        let frames = [
            input(1, "c1", "{\"a\""),
            input(2, "c1", ":1}"),
            input(3, "c2", "{"),
        ];
        let seen = read(&lines(&frames, rb_ipc::MAX_FRAME_BYTES).unwrap());
        let calls: Vec<(u64, &str, &str)> = seen
            .iter()
            .map(|(seq, _, event)| match event {
                Event::ToolUseDelta { id, partial_json } => {
                    (*seq, id.as_str(), partial_json.as_str())
                }
                _ => panic!("{event:?}"),
            })
            .collect();
        assert_eq!(calls, [(2, "c1", "{\"a\":1}"), (3, "c2", "{")]);
    }

    #[test]
    fn a_joined_line_past_the_bound_goes_out_as_its_frames() {
        let frames = [text(1, 1, "aaaa"), text(2, 1, "bbbb")];
        let one = frames[0].line().unwrap().len() - 1;
        let lines = lines(&frames, one).unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|line| matches!(line, Line::Frame(_))));

        let push = Frame::new(ServerMessage::Push {
            event: ServerEvent::Info {
                message: "x".repeat(64),
            },
        });
        assert!(super::lines(&[push], 16).is_err(), "a frame past the bound");
    }
}
