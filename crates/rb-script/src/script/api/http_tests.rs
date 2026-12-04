//! `rb.http` from Lua against a small server on the loopback: results,
//! redirects, limits, and the hosts a plugin may reach (plugins 6.3).

use super::test_support::*;
use rb_testing::TestDir;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What the server was asked.
#[derive(Clone, Debug, Default)]
struct Seen {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

type Reply = Box<dyn Fn(&Seen) -> String + Send + Sync>;

/// A server that answers each request with what `reply` writes (a whole
/// HTTP/1.1 response) and keeps what it saw.
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start(reply: impl Fn(&Seen) -> String + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let reply: Arc<Reply> = Arc::new(Box::new(reply));
        let log = seen.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (reply, log) = (reply.clone(), log.clone());
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..n]);
                        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
                    let mut lines = head.lines();
                    let mut first = lines.next().unwrap_or_default().split(' ');
                    let mut seen = Seen {
                        method: first.next().unwrap_or_default().to_string(),
                        path: first.next().unwrap_or_default().to_string(),
                        ..Seen::default()
                    };
                    for line in lines {
                        if let Some((name, value)) = line.split_once(':') {
                            seen.headers
                                .insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                        }
                    }
                    let length: usize = seen
                        .headers
                        .get("content-length")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    while buffer.len() < head_end + length {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..n]);
                    }
                    seen.body = String::from_utf8_lossy(&buffer[head_end..]).into_owned();
                    let response = reply(&seen);
                    log.lock().unwrap().push(seen);
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self { port, seen, task }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn response(status: &str, headers: &[(&str, &str)], body: &str) -> String {
    let mut text = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        text.push_str(&format!("{name}: {value}\r\n"));
    }
    text.push_str("\r\n");
    text.push_str(body);
    text
}

fn host() -> (TestDir, Arc<crate::script::LuaHost>) {
    let dir = TestDir::new();
    let host = host_in(dir.path(), dir.path());
    (dir, host)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_returns_status_headers_body_url_and_a_json_reader() {
    let (_dir, host) = host();
    let server = Server::start(|_| {
        response(
            "200 OK",
            &[
                ("Content-Type", "application/json"),
                ("X-Thing", "a"),
                ("x-thing", "b"),
            ],
            r#"{"n":[1,2,null]}"#,
        )
    })
    .await;
    let got = ok(
        &host,
        "user",
        &format!(
            r#"
            local r = rb.http.get("{}")
            local j = r.json()
            return {{ r.status, r.headers["content-type"], r.headers["x-thing"], r.body, r.url, #j.n, j.n[3] == rb.json.null }}
            "#,
            server.url("/data")
        ),
    )
    .await;
    assert_eq!(
        got,
        json!([
            200,
            "application/json",
            "a, b",
            r#"{"n":[1,2,null]}"#,
            server.url("/data"),
            3,
            true
        ])
    );
    assert_eq!(server.seen()[0].method, "GET");
    assert!(
        server.seen()[0]
            .headers
            .get("user-agent")
            .is_some_and(|ua| ua.starts_with("rustbucket/"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_sends_a_method_headers_query_and_a_json_body() {
    let (_dir, host) = host();
    let server = Server::start(|seen| {
        response(
            "201 Created",
            &[],
            &format!("{} {}", seen.method, seen.path),
        )
    })
    .await;
    let got = ok(
        &host,
        "user",
        &format!(
            r#"
            local r = rb.http.request({{
              url = "{}",
              method = "post",
              headers = {{ ["X-Token"] = "t" }},
              query = {{ b = "2 3", a = "1" }},
              json = {{ hello = "world" }},
            }})
            return {{ r.status, r.body }}
            "#,
            server.url("/items")
        ),
    )
    .await;
    assert_eq!(got, json!([201, "POST /items?a=1&b=2+3"]));
    let seen = &server.seen()[0];
    assert_eq!(seen.body, r#"{"hello":"world"}"#);
    assert_eq!(
        seen.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(seen.headers.get("x-token").map(String::as_str), Some("t"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_4xx_or_5xx_is_a_result_and_a_json_reader_refuses_text() {
    let (_dir, host) = host();
    let server = Server::start(|seen| {
        if seen.path == "/missing" {
            response("404 Not Found", &[], "nothing here")
        } else {
            response("500 Server Error", &[], "oops")
        }
    })
    .await;
    let got = ok(
        &host,
        "user",
        &format!(
            r#"
            local a = rb.http.get("{0}/missing")
            local b = rb.http.get("{0}/other")
            local ok, err = pcall(a.json)
            return {{ a.status, a.body, b.status, ok, err }}
            "#,
            server.url("")
        ),
    )
    .await;
    assert_eq!(got[0], json!(404));
    assert_eq!(got[1], json!("nothing here"));
    assert_eq!(got[2], json!(500));
    assert_eq!(got[3], json!(false));
    assert!(
        got[4]
            .as_str()
            .unwrap()
            .contains("http: the body is not JSON"),
        "{}",
        got[4]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redirects_are_followed_up_to_five_and_can_be_left_alone() {
    let (_dir, host) = host();
    let server = Server::start(|seen| match seen.path.as_str() {
        "/start" => response("302 Found", &[("Location", "/middle")], ""),
        "/middle" => response("301 Moved", &[("Location", "/end")], ""),
        "/end" => response("200 OK", &[], "arrived"),
        "/loop" => response("302 Found", &[("Location", "/loop")], ""),
        _ => response("404 Not Found", &[], ""),
    })
    .await;
    let got = ok(
        &host,
        "user",
        &format!(
            r#"
            local followed = rb.http.get("{0}/start")
            local left = rb.http.get("{0}/start", {{ follow_redirects = false }})
            local ok, err = pcall(rb.http.get, "{0}/loop")
            return {{ followed.status, followed.body, followed.url, left.status, left.headers.location, ok, err }}
            "#,
            server.url("")
        ),
    )
    .await;
    let head: Vec<Value> = got.as_array().unwrap()[..5].to_vec();
    assert_eq!(
        head,
        [
            json!(200),
            json!("arrived"),
            json!(server.url("/end")),
            json!(302),
            json!("/middle")
        ]
    );
    assert_eq!(got[5], json!(false));
    assert!(
        got[6].as_str().unwrap().contains("more than 5 redirects"),
        "{}",
        got[6]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_after_a_303_becomes_a_get_and_a_307_keeps_its_method_and_body() {
    let (_dir, host) = host();
    let server = Server::start(|seen| match seen.path.as_str() {
        "/see-other" => response("303 See Other", &[("Location", "/final")], ""),
        "/temporary" => response("307 Temporary Redirect", &[("Location", "/final")], ""),
        _ => response("200 OK", &[], "done"),
    })
    .await;
    ok(
        &host,
        "user",
        &format!(
            r#"
            rb.http.request({{ url = "{0}/see-other", method = "POST", body = "payload" }})
            rb.http.request({{ url = "{0}/temporary", method = "POST", body = "payload" }})
            "#,
            server.url("")
        ),
    )
    .await;
    let finals: Vec<Seen> = server
        .seen()
        .into_iter()
        .filter(|s| s.path == "/final")
        .collect();
    assert_eq!(finals.len(), 2);
    let methods: Vec<&str> = finals.iter().map(|s| s.method.as_str()).collect();
    assert!(
        methods.contains(&"GET") && methods.contains(&"POST"),
        "{methods:?}"
    );
    let post = finals.iter().find(|s| s.method == "POST").unwrap();
    assert_eq!(post.body, "payload");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credentials_do_not_follow_a_redirect_to_another_host() {
    let (_dir, host) = host();
    let target = Server::start(|_| response("200 OK", &[], "target")).await;
    let origin_target = target.port;
    let origin = Server::start(move |_| {
        response(
            "302 Found",
            &[("Location", &format!("http://localhost:{origin_target}/x"))],
            "",
        )
    })
    .await;
    ok(
        &host,
        "user",
        &format!(
            r#"rb.http.get("{}", {{ headers = {{ Authorization = "Bearer secret", ["X-Other"] = "kept" }} }})"#,
            origin.url("/")
        ),
    )
    .await;
    assert!(origin.seen()[0].headers.contains_key("authorization"));
    let there = &target.seen()[0];
    assert!(!there.headers.contains_key("authorization"), "{there:?}");
    assert_eq!(
        there.headers.get("x-other").map(String::as_str),
        Some("kept")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_over_max_bytes_a_slow_server_and_a_dead_port_raise_http_errors() {
    let (_dir, host) = host();
    let server = Server::start(|seen| {
        if seen.path == "/slow" {
            // Never answers within the timeout: the connection is held open.
            String::new()
        } else {
            response("200 OK", &[], &"x".repeat(1000))
        }
    })
    .await;
    // A server that holds a connection open without a response.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_port = silent.local_addr().unwrap().port();
    let holder = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = silent.accept().await {
            held.push(stream);
        }
    });
    let dead = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let got = ok(
        &host,
        "user",
        &format!(
            r#"
            local _, big = pcall(rb.http.get, "{big}", {{ max_bytes = 100 }})
            local _, slow = pcall(rb.http.get, "http://127.0.0.1:{silent_port}/", {{ timeout_ms = 300 }})
            local _, dead = pcall(rb.http.get, "http://127.0.0.1:{dead}/")
            local fits = rb.http.get("{big}", {{ max_bytes = 1000 }})
            return {{ big, slow, dead, #fits.body }}
            "#,
            big = server.url("/big"),
        ),
    )
    .await;
    holder.abort();
    assert!(
        got[0]
            .as_str()
            .unwrap()
            .contains("http: the response is over max_bytes (100)"),
        "{}",
        got[0]
    );
    assert!(
        got[1]
            .as_str()
            .unwrap()
            .contains("http: timed out after 300 ms"),
        "{}",
        got[1]
    );
    assert!(got[2].as_str().unwrap().starts_with("http: "), "{}", got[2]);
    assert_eq!(got[3], json!(1000));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_may_reach_only_the_hosts_its_manifest_lists() {
    let (_dir, host) = host();
    let server = Server::start(|_| response("200 OK", &[], "hi")).await;
    let mut options = Map::new();
    options.insert(
        "service".to_string(),
        Value::String(format!("http://127.0.0.1:{}", server.port)),
    );
    plugins(
        &host,
        &[
            ("bare", json!({}), json!([])),
            ("elsewhere", json!({ "net": ["example.org"] }), json!([])),
            ("listed", json!({ "net": ["127.0.0.1"] }), json!([])),
            ("any", json!({ "net": true }), json!([])),
        ],
    );
    let url = server.url("/");
    for name in ["get", "request"] {
        let code = if name == "get" {
            format!(r#"return rb.http.get("{url}")"#)
        } else {
            format!(r#"return rb.http.request({{ url = "{url}" }})"#)
        };
        let error = refused(&host, "plugin:bare", &code).await;
        assert!(
            error.contains(&format!(
                "rb.http.{name}: plugin bare does not declare the net capability"
            )),
            "{name}: {error}"
        );
    }
    let error = refused(
        &host,
        "plugin:elsewhere",
        &format!(r#"return rb.http.get("{url}")"#),
    )
    .await;
    assert!(
        error.contains("plugin elsewhere may not reach 127.0.0.1"),
        "{error}"
    );
    assert_eq!(
        ok(
            &host,
            "plugin:listed",
            &format!(r#"return rb.http.get("{url}").body"#)
        )
        .await,
        json!("hi")
    );
    assert_eq!(
        ok(
            &host,
            "plugin:any",
            &format!(r#"return rb.http.get("{url}").body"#)
        )
        .await,
        json!("hi")
    );
    // A `$opt:` entry names the host of an option's value.
    plugin_with_options(
        &host,
        "configured",
        json!({ "net": ["$opt:service"] }),
        options,
    );
    assert_eq!(
        ok(
            &host,
            "plugin:configured",
            &format!(r#"return rb.http.get("{url}").body"#)
        )
        .await,
        json!("hi")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_is_held_to_its_hosts_across_redirects() {
    let (_dir, host) = host();
    let port = Arc::new(Mutex::new(0u16));
    let seen_port = port.clone();
    let server = Server::start(move |_| {
        let port = *seen_port.lock().unwrap();
        response(
            "302 Found",
            &[("Location", &format!("http://localhost:{port}/other"))],
            "",
        )
    })
    .await;
    *port.lock().unwrap() = server.port;
    plugins(
        &host,
        &[("narrow", json!({ "net": ["127.0.0.1"] }), json!([]))],
    );
    let error = refused(
        &host,
        "plugin:narrow",
        &format!(r#"return rb.http.get("{}")"#, server.url("/")),
    )
    .await;
    assert!(
        error.contains("http: redirect refused: plugin narrow may not reach localhost"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_spec_is_named() {
    let (_dir, host) = host();
    for (code, needle) in [
        (r#"rb.http.request({})"#, "url is required"),
        (
            r#"rb.http.request({ url = "ftp://x/" })"#,
            "url must be http or https",
        ),
        (
            r#"rb.http.request({ url = "http://x/", flavour = 1 })"#,
            "unknown key",
        ),
        (
            r#"rb.http.request({ url = "http://x/", body = "a", json = {} })"#,
            "give body or json, not both",
        ),
        (
            r#"rb.http.request({ url = "http://x/", method = "no way" })"#,
            "not a valid HTTP method",
        ),
        (
            r#"rb.http.get("http://x/", { method = "POST" })"#,
            "the method is GET",
        ),
        (
            r#"rb.http.request({ url = "http://x/", timeout_ms = 0 })"#,
            "timeout_ms must be a positive integer",
        ),
    ] {
        let error = refused(&host, "user", code).await;
        assert!(error.contains(needle), "{code}: {error}");
    }
}
