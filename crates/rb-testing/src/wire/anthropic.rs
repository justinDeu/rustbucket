//! The Anthropic Messages dialect: named SSE events from `message_start` to
//! `message_stop`.

use super::script::Delivery;
use super::sse::{Event, mark_split, pieces, send};
use serde_json::{Value, json};
use tokio::net::TcpStream;

fn message_start() -> Event {
    // Fixed numbers, so scenarios can assert on them: 11 input tokens and
    // 7 output tokens per request.
    Event::named(
        "message_start",
        &json!({"type": "message_start", "message": {
            "id": "msg_fake", "type": "message", "role": "assistant", "content": [],
            "model": "fake-1", "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 11, "output_tokens": 1}
        }}),
    )
}

fn block_start(index: usize, block: Value) -> Event {
    Event::named(
        "content_block_start",
        &json!({"type": "content_block_start", "index": index, "content_block": block}),
    )
}

fn block_delta(index: usize, delta: Value) -> Event {
    Event::named(
        "content_block_delta",
        &json!({"type": "content_block_delta", "index": index, "delta": delta}),
    )
}

fn block_stop(index: usize) -> Event {
    Event::named(
        "content_block_stop",
        &json!({"type": "content_block_stop", "index": index}),
    )
}

fn finish(events: &mut Vec<Event>, stop_reason: &str) {
    events.push(Event::named(
        "message_delta",
        &json!({"type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": null},
            "usage": {"output_tokens": 7}}),
    ));
    events.push(Event::named(
        "message_stop",
        &json!({"type": "message_stop"}),
    ));
}

pub(crate) async fn stream_text(
    stream: &mut TcpStream,
    text: &str,
    delivery: &Delivery,
) -> std::io::Result<()> {
    let mut events = vec![
        message_start(),
        block_start(0, json!({"type": "text", "text": ""})),
    ];
    let mut offset = 0;
    for piece in pieces(text) {
        let mut event = block_delta(0, json!({"type": "text_delta", "text": piece}));
        mark_split(&mut event, &piece, offset, delivery);
        offset += piece.len();
        events.push(event);
    }
    events.push(block_stop(0));
    finish(&mut events, "end_turn");
    send(stream, events, delivery).await
}

pub(crate) async fn stream_tools(
    stream: &mut TcpStream,
    calls: &[(String, String, Value)],
    delivery: &Delivery,
) -> std::io::Result<()> {
    let mut events = vec![message_start()];
    for (index, (id, name, args)) in calls.iter().enumerate() {
        let args = args.to_string();
        let (head, tail) = args.split_at(args.len() / 2);
        events.push(block_start(
            index,
            json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
        ));
        for part in [head, tail] {
            events.push(block_delta(
                index,
                json!({"type": "input_json_delta", "partial_json": part}),
            ));
        }
        events.push(block_stop(index));
    }
    finish(&mut events, "tool_use");
    send(stream, events, delivery).await
}

pub(crate) async fn stream_error(
    stream: &mut TcpStream,
    message: &str,
    delivery: &Delivery,
) -> std::io::Result<()> {
    let events = vec![
        message_start(),
        block_start(0, json!({"type": "text", "text": ""})),
        block_delta(0, json!({"type": "text_delta", "text": "par"})),
        Event::named(
            "error",
            &json!({"type": "error", "error": {"type": "overloaded_error", "message": message}}),
        ),
    ];
    send(stream, events, delivery).await
}
