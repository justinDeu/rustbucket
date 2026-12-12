//! Server-sent events decoding shared by every streaming driver.
//!
//! [`SseDecoder`] turns raw bytes into events. [`SseReader`] feeds it from an
//! HTTP response body and enforces the idle timeout. [`pump`] is the read
//! loop the drivers run.

use crate::error::ProviderError;
use anyhow::Result;
use futures_util::{Stream, StreamExt};
use serde_json::Value;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::sync::mpsc;

/// One dispatched server-sent event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` field, when the server sent one.
    pub event: Option<String>,
    /// The `data:` lines of the event joined with `\n`.
    pub data: String,
}

/// Unknown event types are forward compatible. Unreadable events are
/// different: a missing delta could change the meaning of a tool call.
fn json_object(data: &str, provider: &str) -> Result<Value, ProviderError> {
    serde_json::from_str::<Value>(data)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| ProviderError::malformed_stream(provider))
}

impl SseEvent {
    /// A Messages or Responses event has a single JSON object.
    pub(crate) fn json(&self, provider: &str) -> Result<Value, ProviderError> {
        json_object(&self.data, provider)
    }

    /// Some Chat Completions endpoints omit the blank line between
    /// documents. Preserve pretty-printed JSON first. On the fallback,
    /// validate every line before emitting any part of this event.
    pub(crate) fn chat_documents(
        &self,
        provider: &str,
    ) -> Result<(Vec<Value>, bool), ProviderError> {
        let data = self.data.trim();
        if data == "[DONE]" {
            return Ok((Vec::new(), true));
        }
        let (body, done) = match data.rsplit_once('\n') {
            Some((body, last)) if last.trim() == "[DONE]" => (body, true),
            _ => (data, false),
        };
        if !body.contains('\n') {
            return Ok((vec![json_object(body, provider)?], done));
        }
        if let Ok(value) = json_object(body, provider) {
            return Ok((vec![value], done));
        }
        let values = body
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| json_object(line, provider))
            .collect::<Result<_, _>>()?;
        Ok((values, done))
    }
}

/// Incremental server-sent events parser.
///
/// Network chunks end at arbitrary byte offsets, including the middle of a
/// multibyte UTF-8 character. The decoder buffers raw bytes and turns a line
/// into text only once its terminator has arrived. A line terminator is a
/// single ASCII byte and can never be part of a multibyte sequence, so a
/// complete line always holds whole characters. Decoding each chunk on its
/// own, as the drivers once did, corrupts every character that straddles two
/// chunks.
///
/// Follows the WHATWG event-stream rules. Lines end in LF, CR, or CRLF. A
/// leading byte-order mark is dropped. Lines that start with `:` are
/// comments. A blank line dispatches the event, and an event with no `data:`
/// line is not dispatched.
#[derive(Debug, Default)]
pub struct SseDecoder {
    /// Bytes of the line still waiting for its terminator.
    buf: Vec<u8>,
    /// How much of `buf` has already been searched for a terminator.
    scanned: usize,
    /// The previous line ended in CR. An LF arriving next belongs to it.
    skip_lf: bool,
    /// False until the first line, where a byte-order mark may appear.
    started: bool,
    event: Option<String>,
    data: String,
    has_data: bool,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a chunk and return every event it completed.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, std::str::Utf8Error> {
        self.buf.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut start = 0;
        loop {
            if self.skip_lf && start < self.buf.len() {
                if self.buf[start] == b'\n' {
                    start += 1;
                }
                self.skip_lf = false;
            }
            let from = self.scanned.max(start);
            let Some(offset) = self.buf[from..]
                .iter()
                .position(|b| *b == b'\n' || *b == b'\r')
            else {
                break;
            };
            let end = from + offset;
            self.skip_lf = self.buf[end] == b'\r';
            let line = std::str::from_utf8(&self.buf[start..end])?.to_owned();
            start = end + 1;
            self.scanned = start;
            if let Some(event) = self.line(&line) {
                events.push(event);
            }
        }
        self.buf.drain(..start);
        // Everything left is one unterminated line that has been searched.
        self.scanned = self.buf.len();
        Ok(events)
    }

    /// Flush at end of stream. A server that closes without the final blank
    /// line still gets its last event delivered.
    pub fn finish(&mut self) -> Result<Option<SseEvent>, std::str::Utf8Error> {
        let rest = std::mem::take(&mut self.buf);
        self.scanned = 0;
        self.skip_lf = false;
        let trailing = if rest.is_empty() {
            None
        } else {
            self.line(std::str::from_utf8(&rest)?)
        };
        // A blank trailing line already dispatched. Otherwise dispatch
        // what has accumulated.
        Ok(trailing.or_else(|| self.dispatch()))
    }

    fn line(&mut self, line: &str) -> Option<SseEvent> {
        let line = if self.started {
            line
        } else {
            self.started = true;
            line.strip_prefix('\u{feff}').unwrap_or(line)
        };
        if line.is_empty() {
            return self.dispatch();
        }
        if line.starts_with(':') {
            // Comment. Servers use these as keep-alives.
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.has_data = true;
            }
            // `id` and `retry` drive browser reconnection, which no driver
            // uses.
            _ => {}
        }
        None
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        if !self.has_data {
            return None;
        }
        self.has_data = false;
        Some(SseEvent {
            event,
            data: std::mem::take(&mut self.data),
        })
    }
}

/// Reads server-sent events from a response body.
pub struct SseReader<S> {
    stream: S,
    decoder: SseDecoder,
    ready: VecDeque<SseEvent>,
    /// Longest silence tolerated between chunks. Any bytes reset it, so
    /// keep-alive comments and pings count as life.
    idle_timeout: Option<Duration>,
    /// Names the provider in error messages.
    provider: String,
    ended: bool,
}

impl<S, B> SseReader<S>
where
    S: Stream<Item = reqwest::Result<B>> + Unpin,
    B: AsRef<[u8]>,
{
    pub fn new(stream: S, provider: impl Into<String>, idle_timeout: Option<Duration>) -> Self {
        Self {
            stream,
            decoder: SseDecoder::new(),
            ready: VecDeque::new(),
            idle_timeout,
            provider: provider.into(),
            ended: false,
        }
    }

    /// The next event, or `None` once the body has ended.
    pub async fn next_event(&mut self) -> Result<Option<SseEvent>, ProviderError> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Ok(Some(event));
            }
            if self.ended {
                return Ok(None);
            }
            let next = match self.idle_timeout {
                Some(idle) => tokio::time::timeout(idle, self.stream.next())
                    .await
                    .map_err(|_| ProviderError::idle_timeout(&self.provider, idle))?,
                None => self.stream.next().await,
            };
            match next {
                Some(Ok(chunk)) => self.ready.extend(
                    self.decoder
                        .feed(chunk.as_ref())
                        .map_err(|_| ProviderError::malformed_stream(&self.provider))?,
                ),
                Some(Err(error)) => {
                    return Err(ProviderError::from_transport(&self.provider, error));
                }
                None => {
                    self.ended = true;
                    self.ready.extend(
                        self.decoder
                            .finish()
                            .map_err(|_| ProviderError::malformed_stream(&self.provider))?,
                    );
                }
            }
        }
    }
}

/// Why [`pump`] stopped reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PumpEnd {
    /// The body ended.
    Eof,
    /// The handler saw the provider's end-of-response event.
    Terminal,
    /// Nobody is listening any more (the turn was cancelled).
    ConsumerGone,
}

/// Hand every event of `reader` to `on_event` until the body ends, the
/// handler returns `true` (it saw the provider's terminal event), or the
/// receiving side of `tx` is dropped.
///
/// Watching `tx` matters: a cancelled turn drops its receiver, and returning
/// here drops the response and closes the connection. Otherwise the driver
/// would keep reading, and the provider keep generating, a reply nobody
/// wants.
pub async fn pump<S, B, T>(
    reader: &mut SseReader<S>,
    tx: &mpsc::UnboundedSender<T>,
    mut on_event: impl FnMut(SseEvent) -> Result<bool>,
) -> Result<PumpEnd>
where
    S: Stream<Item = reqwest::Result<B>> + Unpin,
    B: AsRef<[u8]>,
{
    loop {
        let event = tokio::select! {
            biased;
            () = tx.closed() => return Ok(PumpEnd::ConsumerGone),
            event = reader.next_event() => event?,
        };
        let Some(event) = event else {
            return Ok(PumpEnd::Eof);
        };
        // An empty data line can be a heartbeat. A nonempty payload
        // must be understood by the driver before it may continue.
        if !event.data.trim().is_empty() && on_event(event)? {
            return Ok(PumpEnd::Terminal);
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Helpers for driving a driver's stream parser from canned bytes.

    /// A streaming `reqwest::Response` whose body arrives as exactly the
    /// given chunks, so a test controls where the network "splits" the
    /// bytes.
    pub fn chunked_response(chunks: Vec<Vec<u8>>) -> reqwest::Response {
        let stream = futures_util::stream::iter(
            chunks
                .into_iter()
                .map(Ok::<_, std::io::Error>)
                .collect::<Vec<_>>(),
        );
        http::Response::new(reqwest::Body::wrap_stream(stream)).into()
    }

    /// Like [`chunked_response`], but the body fails with a connection reset
    /// after the chunks.
    pub fn broken_response(chunks: Vec<Vec<u8>>) -> reqwest::Response {
        let mut items: Vec<Result<Vec<u8>, std::io::Error>> = chunks.into_iter().map(Ok).collect();
        items.push(Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset by peer",
        )));
        http::Response::new(reqwest::Body::wrap_stream(futures_util::stream::iter(
            items,
        )))
        .into()
    }

    /// A response that delivers `chunks` and then never ends: a stalled
    /// provider.
    pub fn stalled_response(chunks: Vec<Vec<u8>>) -> reqwest::Response {
        use futures_util::StreamExt;
        let head = futures_util::stream::iter(
            chunks
                .into_iter()
                .map(Ok::<_, std::io::Error>)
                .collect::<Vec<_>>(),
        );
        let stream = head.chain(futures_util::stream::pending());
        http::Response::new(reqwest::Body::wrap_stream(stream)).into()
    }

    /// Every way to cut `bytes` into two chunks, including the uncut body.
    pub fn every_two_way_split(bytes: &[u8]) -> Vec<Vec<Vec<u8>>> {
        (0..=bytes.len())
            .map(|at| {
                let (head, tail) = bytes.split_at(at);
                [head, tail]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .map(<[u8]>::to_vec)
                    .collect()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::error::ProviderErrorKind;

    /// Accented Latin (2 bytes), CJK (3 bytes), and emoji (4 bytes, one of
    /// them a multi-codepoint sequence).
    const MULTIBYTE: &str = "café naïve 日本語のテキスト 中文 한국어 🦀 👩‍💻 ✅";

    fn decode_all(chunks: &[Vec<u8>]) -> Vec<SseEvent> {
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(decoder.feed(chunk).unwrap());
        }
        events.extend(decoder.finish().unwrap());
        events
    }

    fn event(event: Option<&str>, data: &str) -> SseEvent {
        SseEvent {
            event: event.map(str::to_string),
            data: data.to_string(),
        }
    }

    #[test]
    fn decodes_event_and_data_fields() {
        let events = decode_all(&[b"event: ping\ndata: {\"a\":1}\n\n".to_vec()]);
        assert_eq!(events, vec![event(Some("ping"), "{\"a\":1}")]);
    }

    #[test]
    fn multibyte_text_survives_a_split_at_every_byte_boundary() {
        let body = format!("event: delta\ndata: {MULTIBYTE}\n\ndata: {MULTIBYTE}\n\n");
        let expected = vec![event(Some("delta"), MULTIBYTE), event(None, MULTIBYTE)];
        let splits = every_two_way_split(body.as_bytes());
        // The fixture really does put a split inside every kind of character.
        assert!(splits.len() > MULTIBYTE.len());
        for chunks in splits {
            assert_eq!(
                decode_all(&chunks),
                expected,
                "corrupted when split as {:?}",
                chunks.iter().map(Vec::len).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn strips_only_one_leading_space_and_handles_missing_space() {
        let events = decode_all(&[b"data:tight\n\ndata:  two spaces\n\n".to_vec()]);
        assert_eq!(
            events,
            vec![event(None, "tight"), event(None, " two spaces")]
        );
    }

    #[test]
    fn json_falls_back_to_one_document_per_line() {
        let joined = event(None, "{\"a\":1}\n{\"b\":2}\n[DONE]");
        assert_eq!(
            joined.chat_documents("test").unwrap(),
            (
                vec![serde_json::json!({"a": 1}), serde_json::json!({"b": 2})],
                true
            )
        );

        let pretty = event(None, "{\n  \"a\": 1\n}");
        assert_eq!(
            pretty.chat_documents("test").unwrap(),
            (vec![serde_json::json!({"a": 1})], false)
        );
    }

    /// A damaged event between valid data and a terminal event cannot
    /// turn into a successful message, even with back-to-back data lines.
    #[tokio::test]
    async fn malformed_data_fails_all_three_drivers_before_the_terminal_event() {
        use crate::ProviderEvent;
        for (driver, terminal) in [
            ("messages", r#"{"type":"message_stop"}"#),
            (
                "responses",
                r#"{"type":"response.completed","response":{"status":"completed"}}"#,
            ),
            ("chat", "[DONE]"),
        ] {
            let body = format!(
                ": heartbeat\n\ndata: {{\"type\":\"unknown_future_event\"}}\n\ndata: {{\"private-fragment\":\n\ndata: {terminal}\n\n"
            );
            for chunks in every_two_way_split(body.as_bytes()) {
                let response = chunked_response(chunks);
                let (tx, mut rx) = mpsc::unbounded_channel();
                let result = match driver {
                    "messages" => crate::anthropic::parse_anthropic_sse(response, &tx, None).await,
                    "responses" => crate::openai::parse_codex_sse(response, &tx, None).await,
                    _ => {
                        crate::openai_compat::parse_chat_completions_sse(
                            response, &tx, "test", None,
                        )
                        .await
                    }
                };
                let error = result.unwrap_err().downcast::<ProviderError>().unwrap();
                assert_eq!(error.kind, ProviderErrorKind::Fatal);
                assert!(!error.message.contains("private-fragment"));
                assert!(matches!(rx.try_recv(), Ok(Ok(ProviderEvent::MessageStart))));
                assert!(rx.try_recv().is_err());
            }
        }
    }

    #[test]
    fn chat_does_not_discard_a_bad_middle_line_or_accept_data_after_done() {
        for data in ["{}\ninvalid\n{}\n[DONE]", "{}\n[DONE]\n{}", "null", "[]"] {
            assert!(event(None, data).chat_documents("test").is_err());
        }
    }

    #[tokio::test]
    async fn malformed_utf8_inside_a_json_string_is_a_stream_error() {
        for end in ["", "\n\n"] {
            let mut body = b"data: {\"text\":\"\xff\"}".to_vec();
            body.extend_from_slice(end.as_bytes());
            let (events, error) = read_all(chunked_response(vec![body]), None).await;
            assert!(events.is_empty());
            assert_eq!(error.unwrap().kind, ProviderErrorKind::Fatal);
        }
    }

    async fn read_all(
        response: reqwest::Response,
        idle: Option<Duration>,
    ) -> (Vec<SseEvent>, Option<ProviderError>) {
        let mut reader = SseReader::new(Box::pin(response.bytes_stream()), "Test", idle);
        let mut events = Vec::new();
        loop {
            match reader.next_event().await {
                Ok(Some(event)) => events.push(event),
                Ok(None) => return (events, None),
                Err(error) => return (events, Some(error)),
            }
        }
    }

    #[tokio::test]
    async fn reader_yields_events_across_chunk_boundaries() {
        let body = format!("data: {MULTIBYTE}\n\ndata: end\n\n");
        for chunks in every_two_way_split(body.as_bytes()) {
            let (events, error) = read_all(chunked_response(chunks), None).await;
            assert!(error.is_none());
            assert_eq!(events, vec![event(None, MULTIBYTE), event(None, "end")]);
        }
    }

    #[tokio::test]
    async fn reader_reports_a_broken_body_as_a_connection_error() {
        let (events, error) =
            read_all(broken_response(vec![b"data: one\n\n".to_vec()]), None).await;
        assert_eq!(events, vec![event(None, "one")]);
        let error = error.expect("a reset body must surface as an error");
        assert_eq!(error.kind, ProviderErrorKind::Connection);
        assert!(error.message.contains("connection to Test failed"));
        assert!(
            error.message.contains("connection reset by peer"),
            "the cause must be named: {}",
            error.message
        );
    }

    #[tokio::test]
    async fn reader_times_out_when_the_stream_goes_silent() {
        let started = std::time::Instant::now();
        let (events, error) = read_all(
            stalled_response(vec![b"data: one\n\n".to_vec()]),
            Some(Duration::from_millis(40)),
        )
        .await;
        assert_eq!(events, vec![event(None, "one")]);
        let error = error.expect("a silent stream must time out");
        assert_eq!(error.kind, ProviderErrorKind::IdleTimeout);
        assert!(error.message.contains("no data from Test"));
        assert!(started.elapsed() >= Duration::from_millis(40));
    }

    /// The idle timeout is a stall timeout: it fires only on silence. A slow
    /// reply whose every gap is shorter than the timeout runs to its end,
    /// however long it takes in all.
    #[tokio::test(start_paused = true)]
    async fn a_slow_but_streaming_body_is_not_cut_off() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<reqwest::Result<Vec<u8>>>();
        let stream = Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }));
        let reader = tokio::spawn(async move {
            let mut reader = SseReader::new(stream, "Test", Some(Duration::from_millis(40)));
            let mut events = Vec::new();
            loop {
                match reader.next_event().await {
                    Ok(Some(event)) => events.push(event),
                    Ok(None) => return Ok(events),
                    Err(error) => return Err(error),
                }
            }
        });
        // Five chunks 30 ms apart: 150 ms in all, never 40 ms of silence.
        for n in 0..5 {
            tokio::time::advance(Duration::from_millis(30)).await;
            tx.send(Ok(format!("data: {n}\n\n").into_bytes())).unwrap();
        }
        drop(tx);
        let events = reader.await.unwrap().expect("no stall, no timeout");
        assert_eq!(events.len(), 5);
    }

    #[tokio::test]
    async fn pump_stops_when_the_consumer_goes_away() {
        let mut reader = SseReader::new(
            Box::pin(stalled_response(vec![b"data: one\n\n".to_vec()]).bytes_stream()),
            "Test",
            None,
        );
        let (tx, rx) = mpsc::unbounded_channel::<()>();
        let mut seen = 0;
        let end = {
            let pumping = pump(&mut reader, &tx, |_| {
                seen += 1;
                Ok(false)
            });
            tokio::pin!(pumping);
            // The stream stalls after one event. Dropping the receiver must
            // end the pump instead of leaving it parked on the body forever.
            let first = tokio::time::timeout(Duration::from_millis(50), &mut pumping).await;
            assert!(first.is_err(), "pump should still be waiting on the body");
            drop(rx);
            tokio::time::timeout(Duration::from_secs(5), &mut pumping)
                .await
                .expect("pump must notice the dropped receiver")
                .expect("pump result")
        };
        assert_eq!(end, PumpEnd::ConsumerGone);
        assert_eq!(seen, 1);
    }

    #[tokio::test]
    async fn pump_stops_at_the_terminal_event() {
        let mut reader = SseReader::new(
            Box::pin(
                stalled_response(vec![b"data: one\n\ndata: stop\n\ndata: late\n\n".to_vec()])
                    .bytes_stream(),
            ),
            "Test",
            None,
        );
        let (tx, _rx) = mpsc::unbounded_channel::<()>();
        let mut seen = Vec::new();
        let end = pump(&mut reader, &tx, |event| {
            let stop = event.data == "stop";
            seen.push(event.data);
            Ok(stop)
        })
        .await
        .expect("pump result");
        // The body never ends, so only the terminal event can stop the pump.
        assert_eq!(end, PumpEnd::Terminal);
        assert_eq!(seen, vec!["one", "stop"]);
    }
}
