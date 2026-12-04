//! What the dialects share: SSE events, how they are written with a
//! delivery's faults, and plain JSON responses.

use super::script::Delivery;
use serde_json::Value;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

/// The pause between the two halves of a split write, long enough for the
/// client to read the first half on its own.
const SPLIT_PAUSE: Duration = Duration::from_millis(50);

/// One SSE event as it goes on the wire, and where to cut it when the
/// delivery splits the stream inside it.
pub(crate) struct Event {
    pub(crate) text: String,
    pub(crate) split: Option<usize>,
}

impl Event {
    pub(crate) fn data(data: &Value) -> Self {
        Self {
            text: format!("data: {data}\n\n"),
            split: None,
        }
    }

    /// An event with an `event:` line, as Anthropic and the Responses API
    /// write them.
    pub(crate) fn named(name: &str, data: &Value) -> Self {
        Self {
            text: format!("event: {name}\ndata: {data}\n\n"),
            split: None,
        }
    }

    pub(crate) fn done() -> Self {
        Self {
            text: "data: [DONE]\n\n".to_string(),
            split: None,
        }
    }
}

/// When the delivery splits the stream inside the text `piece` of `event`,
/// whose first byte is byte `offset` of the whole reply, note where.
pub(crate) fn mark_split(event: &mut Event, piece: &str, offset: usize, delivery: &Delivery) {
    if let Some(byte) = delivery.split_at
        && (offset..offset + piece.len()).contains(&byte)
    {
        let at = event
            .text
            .find(piece)
            .expect("split_at needs text that JSON carries unescaped");
        event.split = Some(at + byte - offset);
    }
}

pub(crate) async fn respond_json(
    stream: &mut TcpStream,
    status: u16,
    body: &str,
    delivery: &Delivery,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} Fake\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        extra_headers(delivery),
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

pub(crate) fn extra_headers(delivery: &Delivery) -> String {
    delivery
        .headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect()
}

/// Write the response head and the events, one write and flush per event,
/// with the delivery's faults, then close the connection.
pub(crate) async fn send(
    stream: &mut TcpStream,
    events: Vec<Event>,
    delivery: &Delivery,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n{}Connection: close\r\n\r\n",
        extra_headers(delivery)
    );
    stream.write_all(head.as_bytes()).await?;
    if delivery.split_at.is_some() {
        // Each half must leave as its own segment.
        stream.set_nodelay(true)?;
    }
    let mut split_done = delivery.split_at.is_none();
    for (index, event) in events.into_iter().enumerate() {
        if delivery.drop_after == Some(index) {
            return stream.shutdown().await;
        }
        if let Some((after, wait)) = delivery.stall
            && after == index
        {
            tokio::time::sleep(wait).await;
        }
        let (mut text, mut split) = (event.text, event.split);
        if delivery.crlf {
            // A split point moves right by one for every `\n` before it.
            split = split.map(|at| at + text[..at].matches('\n').count());
            text = text.replace('\n', "\r\n");
        }
        let bytes = text.as_bytes();
        match split {
            Some(at) => {
                stream.write_all(&bytes[..at]).await?;
                stream.flush().await?;
                tokio::time::sleep(SPLIT_PAUSE).await;
                stream.write_all(&bytes[at..]).await?;
                split_done = true;
            }
            None => stream.write_all(bytes).await?,
        }
        stream.flush().await?;
    }
    assert!(
        split_done,
        "split_at({:?}) found no such byte in the reply",
        delivery.split_at
    );
    stream.shutdown().await
}

/// `text` cut into up to three deltas, on char boundaries.
pub(crate) fn pieces(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let size = chars.len().div_ceil(3).max(1);
    chars.chunks(size).map(|c| c.iter().collect()).collect()
}
