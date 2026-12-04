//! What the fake model answers: one [`Reply`] per request, from a [`Script`].

use serde_json::Value;
use std::time::Duration;

/// One reply of the fake model to one `chat/completions` request.
#[derive(Clone, Debug)]
pub enum Reply {
    /// Streamed text, cut into a few deltas.
    Text(String),
    /// Tool calls, as `(call id, tool name, arguments)`.
    Tools(Vec<(String, String, Value)>),
    /// An HTTP error before any stream starts.
    Http { status: u16, body: String },
    /// An error object inside the stream after the first delta, as some
    /// servers report a failure that happens after the `200`.
    StreamError(String),
    /// Accept the request and never answer.
    Hang,
    /// Wait, then send the other reply.
    After(Duration, Box<Reply>),
    /// The other reply, delivered with the faults and headers of
    /// [`Delivery`]. Built by [`Reply::header`], [`Reply::crlf`],
    /// [`Reply::stall`] and [`Reply::drop_after`].
    Delivered(Box<Reply>, Delivery),
}

/// How a reply travels: extra response headers, and the transport faults a
/// real network or a real server produces. The default is a clean delivery.
#[derive(Clone, Debug, Default)]
pub struct Delivery {
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) split_at: Option<usize>,
    pub(crate) crlf: bool,
    pub(crate) stall: Option<(usize, Duration)>,
    pub(crate) drop_after: Option<usize>,
}

impl Reply {
    /// Send `name: value` with the response, such as `retry-after` on a 429.
    pub fn header(self, name: &str, value: &str) -> Self {
        self.deliver(|d| d.headers.push((name.to_string(), value.to_string())))
    }

    /// End every SSE line with `\r\n` in place of `\n`.
    pub fn crlf(self) -> Self {
        self.deliver(|d| d.crlf = true)
    }

    /// Pause for `wait` after the first `after_events` SSE events.
    pub fn stall(self, after_events: usize, wait: Duration) -> Self {
        self.deliver(|d| d.stall = Some((after_events, wait)))
    }

    /// Close the connection after the first `events` SSE events, with no
    /// `[DONE]`.
    pub fn drop_after(self, events: usize) -> Self {
        self.deliver(|d| d.drop_after = Some(events))
    }

    fn deliver(self, change: impl FnOnce(&mut Delivery)) -> Self {
        let (reply, mut delivery) = match self {
            Reply::Delivered(reply, delivery) => (*reply, delivery),
            other => (other, Delivery::default()),
        };
        change(&mut delivery);
        Reply::Delivered(Box::new(reply), delivery)
    }
}

/// Decides a reply from the request's index (from 0) and its JSON body.
type Responder = dyn Fn(usize, &Value) -> Reply + Send + Sync;

/// The fake model's replies: one per request in order, or computed. A
/// request past the end of the list gets an HTTP 500 that says so, so a
/// scenario that makes more requests than it planned fails loudly.
#[derive(Default)]
pub struct Script {
    replies: Vec<Reply>,
    computed: Option<Box<Responder>>,
}

impl Script {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every reply comes from `f`.
    pub fn with(f: impl Fn(usize, &Value) -> Reply + Send + Sync + 'static) -> Self {
        Self {
            replies: Vec::new(),
            computed: Some(Box::new(f)),
        }
    }

    pub fn text(self, text: &str) -> Self {
        self.reply(Reply::Text(text.to_string()))
    }

    pub fn tool(self, id: &str, name: &str, args: Value) -> Self {
        self.reply(Reply::Tools(vec![(id.to_string(), name.to_string(), args)]))
    }

    pub fn reply(mut self, reply: Reply) -> Self {
        self.replies.push(reply);
        self
    }

    pub(crate) fn next(&self, index: usize, body: &Value) -> Reply {
        if let Some(f) = &self.computed {
            return f(index, body);
        }
        self.replies.get(index).cloned().unwrap_or(Reply::Http {
            status: 500,
            body: format!("the script has no reply for request {index}"),
        })
    }
}
