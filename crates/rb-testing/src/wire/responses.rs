//! The OpenAI Responses dialect the Codex backend speaks: `response.*` SSE
//! events ending in `response.completed`.

use super::script::Delivery;
use super::sse::{Event, mark_split, pieces, send};
use serde_json::{Value, json};
use tokio::net::TcpStream;

fn event(kind: &str, mut data: Value) -> Event {
    data["type"] = json!(kind);
    Event::named(kind, &data)
}

fn created() -> Event {
    event(
        "response.created",
        json!({"response": {"id": "resp_fake", "status": "in_progress"}}),
    )
}

/// The event that ends a stream. Fixed numbers, so scenarios can assert on
/// them: 11 input tokens and 7 output tokens per request.
fn completed() -> Event {
    event(
        "response.completed",
        json!({"response": {"id": "resp_fake", "status": "completed", "usage": {
            "input_tokens": 11, "output_tokens": 7, "total_tokens": 18
        }}}),
    )
}

pub(crate) async fn stream_text(
    stream: &mut TcpStream,
    text: &str,
    delivery: &Delivery,
) -> std::io::Result<()> {
    let item = |content: Value| json!({"type": "message", "id": "msg_fake", "role": "assistant", "content": content});
    let mut events = vec![
        created(),
        event(
            "response.output_item.added",
            json!({"output_index": 0, "item": item(json!([]))}),
        ),
    ];
    let mut offset = 0;
    for piece in pieces(text) {
        let mut delta = event(
            "response.output_text.delta",
            json!({"item_id": "msg_fake", "output_index": 0, "content_index": 0, "delta": piece}),
        );
        mark_split(&mut delta, &piece, offset, delivery);
        offset += piece.len();
        events.push(delta);
    }
    events.push(event(
        "response.output_item.done",
        json!({"output_index": 0, "item": item(json!([{"type": "output_text", "text": text}]))}),
    ));
    events.push(completed());
    send(stream, events, delivery).await
}

pub(crate) async fn stream_tools(
    stream: &mut TcpStream,
    calls: &[(String, String, Value)],
    delivery: &Delivery,
) -> std::io::Result<()> {
    let mut events = vec![created()];
    for (index, (id, name, args)) in calls.iter().enumerate() {
        let args = args.to_string();
        let item_id = format!("fc_{index}");
        let item = |arguments: &str| {
            json!({"type": "function_call", "id": item_id, "call_id": id,
                "name": name, "arguments": arguments})
        };
        events.push(event(
            "response.output_item.added",
            json!({"output_index": index, "item": item("")}),
        ));
        let (head, tail) = args.split_at(args.len() / 2);
        for part in [head, tail] {
            events.push(event(
                "response.function_call_arguments.delta",
                json!({"item_id": item_id, "output_index": index, "delta": part}),
            ));
        }
        events.push(event(
            "response.output_item.done",
            json!({"output_index": index, "item": item(&args)}),
        ));
    }
    events.push(completed());
    send(stream, events, delivery).await
}

pub(crate) async fn stream_error(
    stream: &mut TcpStream,
    message: &str,
    delivery: &Delivery,
) -> std::io::Result<()> {
    let events = vec![
        created(),
        event(
            "response.output_item.added",
            json!({"output_index": 0, "item": {"type": "message", "id": "msg_fake",
                "role": "assistant", "content": []}}),
        ),
        event(
            "response.output_text.delta",
            json!({"item_id": "msg_fake", "output_index": 0, "content_index": 0, "delta": "par"}),
        ),
        event("error", json!({"code": "server_error", "message": message})),
    ];
    send(stream, events, delivery).await
}
