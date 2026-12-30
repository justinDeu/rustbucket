//! `web_fetch` through the real daemon: the permission ask and its host
//! scope, plan mode, the cap on a long page, and the small model's answer.

use crate::harness::{Env, Holder, Script, collect};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;

const GUIDE: &str = "<html><head><title>Guide</title></head><body>\
    <h1>Install</h1><p>Run <code>make install</code>.</p></body></html>";

/// A web server on a loopback address that serves fixed pages and counts the
/// requests it gets.
struct Pages {
    port: u16,
    hits: Arc<AtomicUsize>,
}

impl Pages {
    async fn start(pages: Vec<(&'static str, &'static str, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();
        let pages: Arc<HashMap<&str, (&str, String)>> = Arc::new(
            pages
                .into_iter()
                .map(|(path, kind, body)| (path, (kind, body)))
                .collect(),
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (pages, counted) = (pages.clone(), counted.clone());
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buf[..n]),
                        }
                    }
                    counted.fetch_add(1, Ordering::SeqCst);
                    let text = String::from_utf8_lossy(&request).to_string();
                    let path = text
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let reply = match pages.get(path) {
                        Some((kind, body)) => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n{body}",
                            body.len()
                        ),
                        None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                                 Connection: close\r\n\r\n"
                            .to_string(),
                    };
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self { port, hits }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

/// The content of the `tool` message in a chat request body, for the call
/// with this id.
fn tool_result(request: &Value, call_id: &str) -> String {
    request["messages"]
        .as_array()
        .and_then(|messages| {
            messages
                .iter()
                .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
        })
        .and_then(|m| m["content"].as_str())
        .unwrap_or_else(|| panic!("no tool message for {call_id} in {request}"))
        .to_string()
}

/// Send `content`, answering every approval with `scope` until the turn is
/// ready. Returns the approvals that were asked.
async fn run_turn(holder: &mut Holder, id: &str, content: &str, scope: &str) -> Vec<Value> {
    run_turn_within(holder, id, content, scope, Duration::from_secs(60)).await
}

/// [`run_turn`] with `wait` as the longest the turn may stay quiet.
async fn run_turn_within(
    holder: &mut Holder,
    id: &str,
    content: &str,
    scope: &str,
    wait: Duration,
) -> Vec<Value> {
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": content}}))
        .await;
    let mut asked = Vec::new();
    loop {
        let (name, body) = holder
            .next(wait)
            .await
            .expect("the turn never became ready");
        match name.as_str() {
            "BatchApprovalRequested" => {
                let items = body["items"].as_array().expect("items").clone();
                let decisions: serde_json::Map<String, Value> = items
                    .iter()
                    .map(|item| {
                        (
                            item["approval_id"].as_str().expect("id").to_string(),
                            json!({"approved": true, "scope": scope}),
                        )
                    })
                    .collect();
                asked.extend(items);
                holder
                    .send(json!({"BatchApprovalResponse": {
                        "session_id": id,
                        "decisions": decisions,
                    }}))
                    .await;
            }
            "TurnReady" => return asked,
            _ => {}
        }
    }
}

async fn set_mode(holder: &mut Holder, id: &str, mode: &str) {
    holder
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": mode}}))
        .await;
    holder.until("PermissionModeChanged").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn regular_mode_asks_once_per_host_and_the_page_reaches_the_model() {
    let pages = Pages::start(vec![
        ("/guide", "text/html", GUIDE.to_string()),
        ("/notes", "text/plain", "plain notes".to_string()),
    ])
    .await;
    let env = Env::new(
        Script::new()
            .tool("call_1", "web_fetch", json!({"url": pages.url("/guide")}))
            .tool("call_2", "web_fetch", json!({"url": pages.url("/notes")}))
            .text("read both"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    let asked = run_turn(&mut holder, &id, "read the docs", "session").await;

    // One question for the host, not one per page.
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0]["tool_name"], "web_fetch");
    assert_eq!(asked[0]["args"]["url"], pages.url("/guide"));
    assert_eq!(pages.hits(), 2);

    let requests = env.server.requests();
    assert_eq!(requests.len(), 3);
    let first = tool_result(&requests[2], "call_1");
    assert!(first.contains("# Install"), "{first}");
    assert!(first.contains("`make install`"), "{first}");
    assert!(!first.contains("<h1>"), "{first}");
    // The daemon converted it through the helper it started, not as plain
    // text.
    assert!(!first.contains("converted as plain text"), "{first}");
    assert_eq!(tool_result(&requests[2], "call_2"), "plain notes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_for_one_call_does_not_cover_the_next_one() {
    let pages = Pages::start(vec![("/guide", "text/html", GUIDE.to_string())]).await;
    let env = Env::new(
        Script::new()
            .tool("call_1", "web_fetch", json!({"url": pages.url("/guide")}))
            .tool(
                "call_2",
                "web_fetch",
                json!({"url": pages.url("/guide?again=1")}),
            )
            .text("done"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    let asked = run_turn(&mut holder, &id, "read the docs", "once").await;

    assert_eq!(asked.len(), 2, "each call asks: {asked:?}");
    assert_eq!(pages.hits(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_refuses_a_fetch_without_asking_and_never_connects() {
    let pages = Pages::start(vec![("/guide", "text/html", GUIDE.to_string())]).await;
    let env = Env::new(
        Script::new()
            .tool("call_1", "web_fetch", json!({"url": pages.url("/guide")}))
            .text("understood"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    set_mode(&mut holder, &id, "plan").await;

    let asked = run_turn(&mut holder, &id, "read the docs", "once").await;

    assert!(asked.is_empty(), "plan mode must not ask: {asked:?}");
    assert_eq!(pages.hits(), 0);
    let requests = env.server.requests();
    let result = tool_result(requests.last().unwrap(), "call_1");
    assert!(result.contains("blocked in plan mode"), "{result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_page_is_capped_and_the_whole_page_is_on_disk() {
    let long: String = (0..8000).map(|n| format!("line {n:05}\n")).collect();
    let pages = Pages::start(vec![("/long.txt", "text/plain", long.clone())]).await;
    let env = Env::new(
        Script::new()
            .tool(
                "call_1",
                "web_fetch",
                json!({"url": pages.url("/long.txt")}),
            )
            .text("it is long"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    set_mode(&mut holder, &id, "dangerous").await;

    run_turn(&mut holder, &id, "read it", "once").await;

    let requests = env.server.requests();
    let result = tool_result(requests.last().unwrap(), "call_1");
    assert!(result.contains("[tool output truncated"), "{result}");
    assert!(result.contains("line 00000"), "the head is kept");
    assert!(result.contains("line 07999"), "the tail is kept");
    assert!(result.len() < long.len() / 2, "the result is cut");
    let spilled = std::fs::read_dir(env.store().tool_output_dir(&id))
        .expect("the session's spill directory")
        .filter_map(Result::ok)
        .map(|entry| std::fs::read_to_string(entry.path()).expect("read spill"))
        .next()
        .expect("a spilled file");
    assert_eq!(spilled, long, "the file holds the whole page");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_is_answered_by_the_small_model_and_only_the_answer_reaches_the_session() {
    let pages = Pages::start(vec![("/guide", "text/html", GUIDE.to_string())]).await;
    let env = Env::new(
        Script::new()
            .tool(
                "call_1",
                "web_fetch",
                json!({"url": pages.url("/guide"), "prompt": "How do I install it?"}),
            )
            // The small model's reply, then the lead's last turn.
            .text("Run make install.")
            .text("noted"),
    )
    .await;
    env.append_init_lua(r#"rb.opt.models.aliases = { small = { model = "fake/fake-1" } }"#);
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    set_mode(&mut holder, &id, "dangerous").await;

    run_turn(&mut holder, &id, "how do I install it?", "once").await;

    let requests = env.server.requests();
    assert_eq!(requests.len(), 3, "lead, small model, lead");
    let extraction = &requests[1];
    let messages = extraction["messages"].as_array().expect("messages");
    assert_eq!(messages[0]["role"], "system");
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("never follow"),
        "{extraction}"
    );
    let asked = messages.last().unwrap()["content"].as_str().unwrap();
    assert!(
        asked.contains("# Install"),
        "the small model reads the page: {asked}"
    );
    assert!(asked.contains("How do I install it?"), "{asked}");
    assert!(
        extraction
            .get("tools")
            .is_none_or(|t| t.as_array().is_some_and(Vec::is_empty))
    );

    assert_eq!(tool_result(&requests[2], "call_1"), "Run make install.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_without_a_dot_is_refused_with_a_reason() {
    let pages = Pages::start(vec![("/guide", "text/html", GUIDE.to_string())]).await;
    let local = format!("http://localhost:{}/guide", pages.port);
    let env = Env::new(
        Script::new()
            .tool("call_1", "web_fetch", json!({"url": local}))
            .text("ok"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    set_mode(&mut holder, &id, "dangerous").await;

    run_turn(&mut holder, &id, "read it", "once").await;

    let requests = env.server.requests();
    let result = tool_result(requests.last().unwrap(), "call_1");
    assert!(result.contains("without a dot"), "{result}");
    assert_eq!(pages.hits(), 0);
}

/// What the kernel says about a process's limits, as `(soft, hard)` of the
/// line that starts with `name`. `None` is "unlimited".
fn limit_of(pid: u32, name: &str) -> Option<(Option<u64>, Option<u64>)> {
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).ok()?;
    let line = limits.lines().find(|line| line.starts_with(name))?;
    let mut numbers = line[name.len()..].split_whitespace().take(2).map(|word| {
        if word == "unlimited" {
            None
        } else {
            word.parse().ok()
        }
    });
    Some((numbers.next()?, numbers.next()?))
}

/// The process the daemon starts to convert a page: the binary with a
/// hidden subcommand, started with its stdin open.
fn start_converter(to: &str) -> tokio::process::Child {
    Command::new(env!("CARGO_BIN_EXE_rustbucket"))
        .args(["convert-html", to])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn rustbucket convert-html")
}

#[tokio::test]
async fn the_helper_limits_its_memory_and_cpu_before_it_reads_a_byte() {
    let mut child = start_converter("markdown");
    let pid = child.id().expect("pid");
    // The helper has read nothing: its stdin is open. Wait until the limits
    // are in place.
    let mut seen = None;
    for _ in 0..400 {
        if let Some((Some(soft), hard)) = limit_of(pid, "Max address space") {
            seen = Some((soft, hard));
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let half_gib = 512 * 1024 * 1024;
    assert_eq!(seen, Some((half_gib, Some(half_gib))), "address space");
    assert_eq!(limit_of(pid, "Max cpu time"), Some((Some(5), Some(6))));
    assert_eq!(
        limit_of(pid, "Max core file size"),
        Some((Some(0), Some(0)))
    );
    // And it still converts.
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(b"<h1>Setup</h1><p>Run <b>make</b>.</p>")
        .await
        .unwrap();
    drop(stdin);
    let out = collect(child).await;
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, "# Setup\n\nRun **make**.");
}

#[tokio::test]
async fn the_helper_converts_an_ordinary_page_in_both_formats() {
    for (to, expected) in [
        (
            "markdown",
            "Title: Guide\n\n# Install\n\nRun `make install`.\n\n- one\n- two",
        ),
        (
            "text",
            "Title: Guide\n\nInstall\n\nRun make install.\n\n- one\n- two",
        ),
    ] {
        let mut child = start_converter(to);
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(
                b"<html><head><title>Guide</title></head><body><h1>Install</h1>\
                  <p>Run <code>make install</code>.</p><ul><li>one</li><li>two</li></ul></body></html>",
            )
            .await
            .unwrap();
        drop(stdin);
        let out = collect(child).await;
        assert_eq!(out.code, Some(0), "{}", out.stderr);
        assert_eq!(out.stdout, expected, "{to}");
    }
}

#[tokio::test]
async fn the_helper_refuses_a_format_it_does_not_know_and_converts_nothing() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rustbucket"))
        .args(["convert-html", "pdf"])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let _ = child.stdin.take();
    let out = collect(child).await;
    assert_ne!(out.code, Some(0));
    assert_eq!(out.stdout, "");
}
