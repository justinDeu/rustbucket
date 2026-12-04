//! A fake model server on `127.0.0.1:0` that speaks a real provider wire
//! format, so the real drivers build the request and parse the stream.
//!
//! ```ignore
//! let server = WireServer::start(Script::new().text("hello")).await;
//! let base_url = server.base_url(Wire::OpenAiChat); // a provider entry's base_url
//! // ... run the code under test against it ...
//! assert_eq!(server.requests()[0]["model"], "fake-1");
//! ```
//!
//! One server speaks all three dialects, each under its own base URL, and
//! one [`Script`] reads the same in each: `text`, `tool` and the faults of
//! [`Reply`] come out in the dialect of the request that asks.

mod anthropic;
mod chat;
mod responses;
mod script;
mod sse;

pub use script::{Delivery, Reply, Script};

use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

/// How long [`WireServer::wait_for_requests`] waits before it fails.
const WAIT_LIMIT: Duration = Duration::from_secs(60);

/// The wire formats the server speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    /// OpenAI-compatible chat completions, the `openai-compat` kind.
    OpenAiChat,
    /// Anthropic Messages, the `anthropic` kind.
    AnthropicMessages,
    /// The OpenAI Responses API of the ChatGPT backend, the `openai-codex`
    /// kind.
    OpenAiResponses,
}

impl Wire {
    pub const ALL: [Wire; 3] = [
        Wire::OpenAiChat,
        Wire::AnthropicMessages,
        Wire::OpenAiResponses,
    ];

    /// What the base URL of this wire ends in, and so where its endpoints
    /// are. Each driver adds its own path to its base URL.
    fn prefix(self) -> &'static str {
        match self {
            Wire::OpenAiChat => "/v1",
            Wire::AnthropicMessages => "/anthropic",
            Wire::OpenAiResponses => "/responses",
        }
    }

    /// The path the model requests of this wire arrive at.
    fn generation_path(self) -> &'static str {
        match self {
            Wire::OpenAiChat => "/v1/chat/completions",
            Wire::AnthropicMessages => "/anthropic/v1/messages",
            Wire::OpenAiResponses => "/responses/codex/responses",
        }
    }
}

/// One model request the server received.
#[derive(Clone, Debug)]
pub struct RecordedRequest {
    pub wire: Wire,
    /// Header names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl RecordedRequest {
    /// The value of header `name`, which is matched without case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// A local server that answers from a [`Script`]. It answers the model
/// requests of every [`Wire`] and the model lists of the chat and Responses
/// wires, and records every model request for the scenario to inspect.
pub struct WireServer {
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    task: tokio::task::JoinHandle<()>,
}

impl WireServer {
    pub async fn start(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake server");
        let port = listener.local_addr().expect("local addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(script);
        let seen = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (script, seen) = (script.clone(), seen.clone());
                tokio::spawn(async move {
                    let _ = serve(stream, script, seen).await;
                });
            }
        });
        Self {
            port,
            requests,
            task,
        }
    }

    /// The base URL a provider entry of `wire`'s kind points at.
    pub fn base_url(&self, wire: Wire) -> String {
        format!("http://127.0.0.1:{}{}", self.port, wire.prefix())
    }

    /// The request bodies received so far, oldest first.
    pub fn requests(&self) -> Vec<Value> {
        self.recorded().into_iter().map(|r| r.body).collect()
    }

    /// The requests received so far with their headers, oldest first.
    pub fn recorded(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("requests lock").clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }

    /// Wait until at least `count` model requests arrived.
    pub async fn wait_for_requests(&self, count: usize) {
        let deadline = tokio::time::Instant::now() + WAIT_LIMIT;
        while self.request_count() < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "only {} of {count} requests arrived",
                self.request_count()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for WireServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Read one HTTP request, answer it, close the connection.
async fn serve(
    mut stream: TcpStream,
    script: Arc<Script>,
    seen: Arc<Mutex<Vec<RecordedRequest>>>,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let header_end = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let request_line = head.lines().next().unwrap_or_default().to_string();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + length {
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body: Value = serde_json::from_slice(&buf[header_end..]).unwrap_or(Value::Null);
    let headers: Vec<(String, String)> = head
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect();

    let clean = Delivery::default();
    let route = request_line.split_whitespace().nth(1).unwrap_or_default();
    let path = route.split('?').next().unwrap_or_default();
    if request_line.starts_with("GET ") {
        let models = match path {
            "/v1/models" => {
                Some(json!({"object": "list", "data": [{"id": "fake-1", "object": "model"}]}))
            }
            "/responses/codex/models" => Some(json!({"models": [
                {"slug": "fake-1", "visibility": "list", "context_window": 100_000}
            ]})),
            _ => None,
        };
        if let Some(models) = models {
            return sse::respond_json(&mut stream, 200, &models.to_string(), &clean).await;
        }
    }
    let wire = Wire::ALL
        .into_iter()
        .find(|wire| request_line.starts_with("POST ") && path == wire.generation_path());
    let Some(wire) = wire else {
        return sse::respond_json(
            &mut stream,
            404,
            r#"{"error":{"message":"not found"}}"#,
            &clean,
        )
        .await;
    };

    let index = {
        let mut seen = seen.lock().expect("requests lock");
        seen.push(RecordedRequest {
            wire,
            headers,
            body: body.clone(),
        });
        seen.len() - 1
    };
    let mut reply = script.next(index, &body);
    let mut delivery = clean;
    loop {
        match reply {
            Reply::After(wait, inner) => {
                tokio::time::sleep(wait).await;
                reply = *inner;
            }
            Reply::Delivered(inner, how) => {
                delivery = how;
                reply = *inner;
            }
            _ => break,
        }
    }
    match reply {
        Reply::Http { status, body } => {
            sse::respond_json(&mut stream, status, &body, &delivery).await
        }
        Reply::Hang => {
            // Hold the connection until the client gives up.
            let mut sink = [0u8; 64];
            while stream.read(&mut sink).await? > 0 {}
            Ok(())
        }
        Reply::Text(text) => match wire {
            Wire::OpenAiChat => chat::stream_text(&mut stream, &text, &delivery).await,
            Wire::AnthropicMessages => anthropic::stream_text(&mut stream, &text, &delivery).await,
            Wire::OpenAiResponses => responses::stream_text(&mut stream, &text, &delivery).await,
        },
        Reply::Tools(calls) => match wire {
            Wire::OpenAiChat => chat::stream_tools(&mut stream, &calls, &delivery).await,
            Wire::AnthropicMessages => {
                anthropic::stream_tools(&mut stream, &calls, &delivery).await
            }
            Wire::OpenAiResponses => responses::stream_tools(&mut stream, &calls, &delivery).await,
        },
        Reply::StreamError(message) => match wire {
            Wire::OpenAiChat => chat::stream_error(&mut stream, &message, &delivery).await,
            Wire::AnthropicMessages => {
                anthropic::stream_error(&mut stream, &message, &delivery).await
            }
            Wire::OpenAiResponses => {
                responses::stream_error(&mut stream, &message, &delivery).await
            }
        },
        Reply::After(..) | Reply::Delivered(..) => unreachable!("unwrapped above"),
    }
}
