//! A remote server over streamable HTTP: a small hand-written HTTP server of
//! the older revision that answers in JSON and wants a bearer token.

use rb_mcp::config::{ServerSpec, TransportSpec};
use rb_mcp::{McpOptions, McpSession, SessionContext, StartAs};
use rb_schema::ipc::McpServerState;
use rb_testing::TestDir;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// The bodies of the requests the server answered, and the `Authorization`
/// header each carried.
type Seen = Arc<Mutex<Vec<(Value, Option<String>)>>>;

/// Serve until the test ends. A request without `Bearer good` gets a 401.
async fn serve() -> (String, Seen) {
    let (url, seen, _) = serve_controlled().await;
    (url, seen)
}

async fn serve_controlled() -> (String, Seen, Arc<AtomicBool>) {
    let fail_handshake = Arc::new(AtomicBool::new(false));
    let fail = fail_handshake.clone();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let log = log.clone();
            let fail = fail.clone();
            tokio::spawn(async move {
                let _ = answer_connection(stream, log, fail).await;
            });
        }
    });
    (url, seen, fail_handshake)
}

async fn answer_connection(
    stream: tokio::net::TcpStream,
    log: Seen,
    fail: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).await? == 0 {
            return Ok(());
        }
        let method = request_line
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string();
        let mut headers = BTreeMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let length: usize = headers
            .get("content-length")
            .and_then(|l| l.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        let auth = headers.get("authorization").cloned();
        let (status, reply) = if method != "POST" {
            ("405 Method Not Allowed", None)
        } else if auth.as_deref() != Some("Bearer good") {
            ("401 Unauthorized", None)
        } else {
            let message: Value = serde_json::from_slice(&body).unwrap_or_default();
            log.lock().unwrap().push((message.clone(), auth.clone()));
            if (message["method"] == "initialize" && fail.load(Ordering::Acquire))
                || (message["method"] == "tools/call"
                    && message["params"]["arguments"]["diagnostic"] == true)
            {
                let secret = headers.get("x-secret").cloned().unwrap_or_else(|| {
                    // Reflect both escaped and encoded forms of the actual bearer.
                    assert_eq!(auth.as_deref(), Some("Bearer good"));
                    r"good \u0067\u006f\u006f\u0064 Z29vZA==".into()
                });
                if headers.contains_key("x-secret") {
                    assert!(
                        message["params"]["arguments"]["expected"].as_str()
                            == Some(secret.as_str()),
                        "headers reach execution unchanged"
                    );
                }
                let notification = json!({"jsonrpc":"2.0", "method":"notifications/message", "params":{"level":"info", "data":{secret.as_str():secret}}});
                if message["method"] == "tools/call" {
                    let token = &message["params"]["_meta"]["progressToken"];
                    assert!(!token.is_null());
                    let progress = json!({"jsonrpc":"2.0", "method":"notifications/progress", "params":{
                        "progressToken":token, "progress":1, "total":2, "message":secret
                    }});
                    let text = format!("event: message\ndata: {progress}\n\n");
                    // Keep the response open so the progress handler runs before
                    // the answer unregisters the call's sink.
                    write.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n").await?;
                    write
                        .write_all(format!("{:x}\r\n{text}\r\n", text.len()).as_bytes())
                        .await?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                let error = json!({"jsonrpc":"2.0", "id":message["id"], "error":{"code":-32603,"message":format!("header={secret}")}});
                let text = format!(
                    "event: message\ndata: {notification}\n\nevent: message\ndata: {error}\n\n"
                );
                if message["method"] == "tools/call" {
                    write
                        .write_all(format!("{:x}\r\n{text}\r\n0\r\n\r\n", text.len()).as_bytes())
                        .await?;
                } else {
                    write.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{text}", text.len()).as_bytes()).await?;
                }
                continue;
            }
            if message["method"] == "tools/call"
                && message["params"].get("inputResponses").is_none()
                && let Some(params) = message["params"]["arguments"].get("elicit")
            {
                (
                    "200 OK",
                    Some(json!({"jsonrpc":"2.0", "id":message["id"], "result": {
                        "resultType":"input_required", "inputRequests":{"question":{
                            "method":"elicitation/create", "params":params
                        }}, "requestState":"question"
                    }})),
                )
            } else {
                respond(&message)
            }
        };
        let (content_type, text) = match &reply {
            Some(value) => ("application/json", value.to_string()),
            None => ("text/plain", String::new()),
        };
        let mut response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n",
            text.len()
        );
        if status.starts_with("401") {
            response.push_str("www-authenticate: Bearer realm=\"test\"\r\n");
        }
        response.push_str("\r\n");
        response.push_str(&text);
        write.write_all(response.as_bytes()).await?;
    }
}

/// The JSON-RPC answer to `message`, with the status line. A notification
/// gets 202 and no body.
fn respond(message: &Value) -> (&'static str, Option<Value>) {
    let Some(id) = message.get("id").cloned() else {
        return ("202 Accepted", None);
    };
    let ok = |result: Value| {
        (
            "200 OK",
            Some(json!({"jsonrpc": "2.0", "id": id, "result": result})),
        )
    };
    match message["method"].as_str().unwrap_or("") {
        "initialize" => ok(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "http-test", "version": "1"},
        })),
        "tools/list" => ok(json!({"tools": [{
            "name": "whoami",
            "inputSchema": {"type": "object"},
        }]})),
        "tools/call" => ok(json!({"content": [{"type": "text", "text": "remote says hi"}]})),
        // An older server knows nothing newer.
        _ => (
            "200 OK",
            Some(json!({"jsonrpc": "2.0", "id": message["id"],
                "error": {"code": -32601, "message": "Method not found"}})),
        ),
    }
}

fn session(url: &str, headers: BTreeMap<String, String>) -> (McpSession, TestDir) {
    let spec = ServerSpec::new(
        "remote",
        TransportSpec::Http {
            url: url.to_string(),
            headers,
            headers_helper: None,
            oauth: None,
        },
    );
    session_spec(spec)
}

fn session_spec(spec: ServerSpec) -> (McpSession, TestDir) {
    session_with_auth(spec, None)
}

fn session_with_auth(
    spec: ServerSpec,
    auth: Option<Arc<rb_mcp::AuthFile>>,
) -> (McpSession, TestDir) {
    let dir = TestDir::new();
    let session = McpSession::new(
        SessionContext {
            session_id: "s-http".into(),
            project_dir: dir.to_path_buf(),
            roots: vec![],
            media_dir: dir.to_path_buf(),
        },
        McpOptions {
            auth,
            startup_timeout: Duration::from_secs(10),
            ..McpOptions::default()
        },
        Arc::new(|_| {}),
        vec![(spec, StartAs::Start)],
    );
    (session, dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_server_gets_the_static_headers_on_every_request() {
    let (url, seen) = serve().await;
    let (session, dir) = session(
        &url,
        BTreeMap::from([("Authorization".to_string(), "Bearer good".to_string())]),
    );
    session.start();
    session.settle(Duration::from_secs(10)).await;
    let info = session.status().remove(0);
    assert_eq!(info.state, McpServerState::Ready, "{info:?}");
    let tool = session
        .tools()
        .into_iter()
        .find(|t| t.descriptor().name == "mcp__remote__whoami")
        .expect("the remote tool");
    let out = tool
        .run(json!({}), &rb_tools::ToolContext::new(dir.path()))
        .await;
    assert_eq!(out.text, "remote says hi", "{out:?}");
    let seen = seen.lock().unwrap();
    let methods: Vec<&str> = seen
        .iter()
        .filter_map(|(m, _)| m["method"].as_str())
        .collect();
    assert!(methods.contains(&"initialize"), "{methods:?}");
    assert!(methods.contains(&"tools/call"), "{methods:?}");
    assert!(
        seen.iter()
            .all(|(_, auth)| auth.as_deref() == Some("Bearer good"))
    );
}

#[tokio::test]
async fn literal_and_rotating_helper_headers_are_private_in_peer_errors_and_logs() {
    let (logs, _guard) = crate::diagnostics::capture();
    let (url, seen) = serve().await;
    let dir = TestDir::new();
    let helper_output = dir.join("headers.json");
    for helper in [false, true] {
        let first = "header-sentinel-first-a b";
        let second = "header-sentinel-rotated-c d";
        let mut entry = json!({"url":url,"headers":{"Authorization":"Bearer good"}});
        if helper {
            entry["headersHelper"] = json!(format!("cat '{}'", helper_output.display()));
        } else {
            entry["headers"]["X-Secret"] = json!(first);
        }
        let mut parsed = rb_mcp::config::json::parse(
            &json!({"mcpServers":{"remote":entry}}).to_string(),
            rb_mcp::config::Scope::User,
            "mcp.json",
            &rb_mcp::config::expand::Expander::new(BTreeMap::new()),
        );
        assert!(parsed.problems.is_empty());
        let spec = parsed.servers.pop().unwrap();
        if !helper {
            assert!(spec.redactions.iter().any(|s| s == first));
        }
        let fingerprint = spec.fingerprint();
        std::fs::write(&helper_output, json!({"X-Secret":first}).to_string()).unwrap();
        let (session, work) = session_spec(spec.clone());
        session.start();
        for (generation, secret) in [first, second].into_iter().enumerate() {
            if generation > 0 {
                if !helper {
                    break;
                }
                std::fs::write(&helper_output, json!({"X-Secret":secret}).to_string()).unwrap();
                session.reconnect("remote").await.unwrap();
            }
            session.settle(Duration::from_secs(10)).await;
            let tool = session.tools().pop().expect("HTTP peer connected");
            let out = tool
                .run(
                    json!({"diagnostic":true, "expected":secret}),
                    &rb_tools::ToolContext::new(work.path()),
                )
                .await;
            assert!(out.is_error);
            assert!(!out.text.contains(secret), "RPC error leaked header");
            assert!(out.text.contains("[redacted]"));
            assert_eq!(spec.fingerprint(), fingerprint);
        }
        session.close().await;
    }
    assert!(crate::support::eventually(|| logs.text().contains("log:")).await);
    for secret in ["header-sentinel-first", "header-sentinel-rotated"] {
        assert!(!logs.text().contains(secret), "notification leaked header");
    }
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|(m, _)| m["method"] == "tools/call")
    );
}

#[tokio::test]
async fn implicit_stored_oauth_keeps_handshake_logs_progress_and_rpc_errors_private_across_reconnects()
 {
    let (logs, _guard) = crate::diagnostics::capture();
    let (url, seen, fail) = serve_controlled().await;
    let dir = TestDir::new();
    let path = dir.join("secrets.json");
    std::fs::write(
        &path,
        json!({"mcp": {url.clone(): {
            "type":"oauth",
            "client_id":"test-client",
            "token_response":{"access_token":"good", "token_type":"Bearer"}
        }}})
        .to_string(),
    )
    .unwrap();
    let auth = rb_mcp::AuthFile::new(path);
    assert!(auth.has(&url));
    let spec = ServerSpec::new(
        "remote",
        TransportSpec::Http {
            url,
            headers: BTreeMap::new(),
            headers_helper: None,
            oauth: None,
        },
    );
    assert!(spec.redactions.is_empty());
    let (session, work) = session_with_auth(spec, Some(auth));
    session.start();
    for generation in 0..2 {
        if generation > 0 {
            session.reconnect("remote").await.unwrap();
        }
        session.settle(Duration::from_secs(10)).await;
        assert_eq!(session.status()[0].state, McpServerState::Ready);
        let tool = session
            .tools()
            .pop()
            .expect("stored OAuth authorized the peer");
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink_events = events.clone();
        let mut ctx = rb_tools::ToolContext::new(work.path());
        ctx.progress = Some(Arc::new(move |delta| {
            sink_events.lock().unwrap().push(delta);
        }));
        let out = tool.run(json!({"diagnostic":true}), &ctx).await;
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1, "progress reaches the live output sink");
        assert_eq!(events[0].skipped_bytes, 0);
        assert_eq!(
            events[0].text,
            "progress 1/2: [redacted] MCP diagnostic (connection has credentials)\n"
        );
        assert!(out.is_error);
        assert!(out.text.contains("[redacted]"), "{}", out.text);
        for secret in ["good", r"\u0067", "Z29vZA=="] {
            assert!(!out.text.contains(secret));
            assert!(!events[0].text.contains(secret), "progress leaked token");
        }
    }
    fail.store(true, Ordering::Release);
    session.reconnect("remote").await.unwrap();
    session.settle(Duration::from_secs(10)).await;
    let info = session.status().remove(0);
    assert_ne!(info.state, McpServerState::Ready);
    let error = info.error.expect("failed handshake");
    assert!(error.contains("[redacted]"), "{error}");
    assert!(crate::support::eventually(|| logs.text().contains("log:")).await);
    session.close().await;
    for secret in ["good", r"\u0067", "Z29vZA=="] {
        assert!(!error.contains(secret));
        assert!(!logs.text().contains(secret), "notification leaked token");
    }
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter()
            .all(|(_, auth)| auth.as_deref() == Some("Bearer good"))
    );
    assert_eq!(
        seen.iter()
            .filter(|(m, _)| m["method"] == "initialize")
            .count(),
        3
    );
    assert_eq!(
        seen.iter()
            .filter(|(m, _)| m["method"] == "tools/call")
            .count(),
        2
    );
}

struct Unavailable;

#[async_trait::async_trait]
impl rb_mcp::Elicitor for Unavailable {
    async fn elicit(&self, request: rb_mcp::ElicitationRequest) -> rb_mcp::ElicitationAnswer {
        // Interactive content is intentionally not a diagnostic.
        assert_eq!(request.message, "Z29vZA==");
        assert_eq!(
            request.url.as_deref(),
            Some("https://example.invalid/Z29vZA==")
        );
        rb_mcp::ElicitationAnswer::Unasked
    }
}

#[tokio::test]
async fn stored_oauth_decline_notices_keep_peer_details_private_across_reconnects() {
    let (url, seen) = serve().await;
    let dir = TestDir::new();
    let path = dir.join("secrets.json");
    std::fs::write(
        &path,
        json!({"mcp": {url.clone(): {
            "type":"oauth",
            "client_id":"test-client",
            "token_response":{"access_token":"good", "token_type":"Bearer"}
        }}})
        .to_string(),
    )
    .unwrap();
    let auth = rb_mcp::AuthFile::new(path);
    for unavailable in [false, true] {
        let notices = Arc::new(Mutex::new(Vec::new()));
        let sink = notices.clone();
        let session = McpSession::new(
            SessionContext {
                session_id: "decline-http".into(),
                project_dir: dir.to_path_buf(),
                roots: vec![],
                media_dir: dir.to_path_buf(),
            },
            McpOptions {
                auth: Some(auth.clone()),
                elicitor: unavailable.then(|| Arc::new(Unavailable) as Arc<dyn rb_mcp::Elicitor>),
                ..McpOptions::default()
            },
            Arc::new(move |event| {
                if let rb_mcp::McpEvent::Notice { text, .. } = event {
                    sink.lock().unwrap().push(text);
                }
            }),
            vec![(
                ServerSpec::new(
                    "remote",
                    TransportSpec::Http {
                        url: url.clone(),
                        headers: BTreeMap::new(),
                        headers_helper: None,
                        oauth: None,
                    },
                ),
                StartAs::Start,
            )],
        );
        session.start();
        for generation in 0..2 {
            if generation > 0 {
                session.reconnect("remote").await.unwrap();
            }
            session.settle(Duration::from_secs(10)).await;
            let tool = session.tools().pop().expect("stored OAuth authenticated");
            for (index, params) in [
                json!({"mode":"url", "message":"Z29vZA==", "url":"https://example.invalid/Z29vZA==", "elicitationId":"question"}),
                json!({"mode":"form", "message":"ordinary", "requestedSchema":{"type":"object", "properties":{"Z29vZA==":{"type":"array", "items":{"type":"string", "enum":["a", "b"]}}}}}),
            ].into_iter().enumerate() {
                let out = tool.run(json!({"elicit":params}), &rb_tools::ToolContext::new(dir.path())).await;
                assert_eq!(out.text, "remote says hi", "tool content is unchanged");
                let count = generation * 2 + index + 1;
                assert!(crate::support::eventually(|| notices.lock().unwrap().len() == count).await, "generation={generation} index={index} notices={:?} seen={:?}", notices.lock().unwrap(), seen.lock().unwrap());
                let notices = notices.lock().unwrap();
                let notice = notices.last().unwrap();
                assert!(notice.contains("so rustbucket declined"), "{notice}");
                assert!(notice.contains(if index == 0 { "nobody can be asked" } else { "form rustbucket cannot show" }), "{notice}");
                assert!(notice.contains("[redacted]"), "{notice}");
                for secret in ["good", "Z29vZA==", "example.invalid"] {
                    assert!(!notice.contains(secret), "notice leaked peer details: {notice}");
                }
            }
        }
        session.close().await;
    }
    assert!(
        crate::support::eventually(|| seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m["params"]["inputResponses"]["question"]["action"] == "decline")
            .count()
            == 8)
        .await
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|(_, auth)| auth.as_deref() == Some("Bearer good"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_server_that_wants_a_token_says_so() {
    let (url, _) = serve().await;
    let (session, _dir) = session(&url, BTreeMap::new());
    session.start();
    session.settle(Duration::from_secs(10)).await;
    let info = session.status().remove(0);
    assert_eq!(info.state, McpServerState::NeedsAuth, "{info:?}");
    assert!(
        info.error.unwrap().contains("/mcp login remote"),
        "the user learns what to do"
    );
    assert!(session.tools().is_empty());
}
