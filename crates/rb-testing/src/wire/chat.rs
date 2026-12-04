//! The chat-completions dialect: SSE chunk objects ending in `[DONE]`.

use super::script::Delivery;
use super::sse::{Event, mark_split, pieces, send};
use serde_json::{Value, json};
use tokio::net::TcpStream;

fn delta(delta: Value, finish: Option<&str>) -> Value {
    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

/// The usage chunk that ends a stream. Fixed numbers, so scenarios can
/// assert on them: 11 prompt tokens and 7 completion tokens per request.
fn finish(events: &mut Vec<Event>) {
    events.push(Event::data(&json!({"choices": [], "usage": {
        "prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18
    }})));
    events.push(Event::done());
}

pub(crate) async fn stream_text(
    stream: &mut TcpStream,
    text: &str,
    delivery: &Delivery,
) -> std::io::Result<()> {
    let mut events = vec![Event::data(&delta(
        json!({"role": "assistant", "content": ""}),
        None,
    ))];
    let mut offset = 0;
    for piece in pieces(text) {
        let mut event = Event::data(&delta(json!({"content": piece}), None));
        mark_split(&mut event, &piece, offset, delivery);
        offset += piece.len();
        events.push(event);
    }
    events.push(Event::data(&delta(json!({}), Some("stop"))));
    finish(&mut events);
    send(stream, events, delivery).await
}

pub(crate) async fn stream_tools(
    stream: &mut TcpStream,
    calls: &[(String, String, Value)],
    delivery: &Delivery,
) -> std::io::Result<()> {
    let mut events = vec![Event::data(&delta(
        json!({"role": "assistant", "content": null}),
        None,
    ))];
    for (index, (id, name, args)) in calls.iter().enumerate() {
        let args = args.to_string();
        let (head, tail) = args.split_at(args.len() / 2);
        events.push(Event::data(&delta(
            json!({"tool_calls": [{"index": index, "id": id, "type": "function",
                "function": {"name": name, "arguments": head}}]}),
            None,
        )));
        events.push(Event::data(&delta(
            json!({"tool_calls": [{"index": index, "function": {"arguments": tail}}]}),
            None,
        )));
    }
    events.push(Event::data(&delta(json!({}), Some("tool_calls"))));
    finish(&mut events);
    send(stream, events, delivery).await
}

pub(crate) async fn stream_error(
    stream: &mut TcpStream,
    message: &str,
    delivery: &Delivery,
) -> std::io::Result<()> {
    let events = vec![
        Event::data(&delta(json!({"role": "assistant", "content": "par"}), None)),
        Event::data(&json!({"error": {"message": message, "type": "server_error"}})),
    ];
    send(stream, events, delivery).await
}
