use super::*;
use crate::page_summary::PageSummary;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// One canned response of the test server.
#[derive(Clone)]
struct Reply {
    status: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn ok(content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: "200 OK",
            headers: vec![("Content-Type", content_type.to_string())],
            body: body.into(),
        }
    }

    fn html(body: &str) -> Self {
        Self::ok("text/html; charset=utf-8", body)
    }

    fn redirect(to: &str) -> Self {
        Self {
            status: "302 Found",
            headers: vec![("Location", to.to_string())],
            body: Vec::new(),
        }
    }

    fn status(status: &'static str) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: b"nope".to_vec(),
        }
    }
}

/// A plain HTTP server on a loopback address: answers each path from a
/// table and counts the requests that reach it.
struct TestServer {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
}

impl TestServer {
    async fn start(routes: Vec<(&str, Reply)>) -> Self {
        Self::start_on("127.0.0.1", routes).await
    }

    async fn start_on(ip: &str, routes: Vec<(&str, Reply)>) -> Self {
        let listener = TcpListener::bind((ip, 0)).await.expect("bind");
        let addr = listener.local_addr().unwrap();
        let routes: Arc<HashMap<String, Reply>> = Arc::new(
            routes
                .into_iter()
                .map(|(path, reply)| (path.to_string(), reply))
                .collect(),
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let routes = routes.clone();
                let counted = counted.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buf[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&request).to_string();
                    let Some(path) = text
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                    else {
                        return;
                    };
                    counted.fetch_add(1, Ordering::SeqCst);
                    let reply = routes
                        .get(path)
                        .cloned()
                        .unwrap_or_else(|| Reply::status("404 Not Found"));
                    let mut head = format!("HTTP/1.1 {}\r\nConnection: close\r\n", reply.status);
                    for (name, value) in &reply.headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str(&format!("Content-Length: {}\r\n\r\n", reply.body.len()));
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&reply.body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self { addr, hits }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

/// The test server has no TLS. It is reached by IP address, which keeps
/// its `http`.
fn plain_tool() -> WebFetchTool {
    WebFetchTool::new()
}

async fn fetch(tool: &WebFetchTool, ctx: &ToolContext, args: serde_json::Value) -> ToolOutput {
    tool.run(args, ctx).await
}

fn ctx() -> ToolContext {
    ToolContext::new(env!("CARGO_MANIFEST_DIR"))
}

/// A page converter that is a shell script. The tool appends the format,
/// which the script reads as `$1`, and writes the page to its stdin.
fn script(body: &str) -> HtmlHelper {
    HtmlHelper::new("sh", ["-c", body, "sh"])
}

/// A call whose host configured `helper` as the page converter.
fn ctx_converting(helper: HtmlHelper) -> ToolContext {
    let mut ctx = ctx();
    ctx.state.insert(helper);
    ctx
}

/// A converter that answers every page with the Markdown of `PAGE`, without
/// reading it. The conversion itself is tested on its own, and through the
/// real binary in the end-to-end tests.
fn markdown_helper() -> HtmlHelper {
    script(
        "cat >/dev/null; \
         printf '# Install\\n\\nRun `make install`, then read [more](/more).\\n'",
    )
}

const PAGE: &str = r#"<html><head><title>Guide</title>
    <style>.x { color: red }</style></head>
    <body><script>track()</script>
    <h1>Install</h1>
    <p>Run <code>make install</code>, then read <a href="/more">more</a>.</p>
    <ul><li>fast</li><li>small</li></ul></body></html>"#;

#[tokio::test]
async fn a_page_is_converted_by_the_helper_the_host_configured() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let ctx = ctx_converting(script("printf 'as %s\\n' \"$1\"; cat >/dev/null"));
    let tool = plain_tool();
    let markdown = fetch(&tool, &ctx, json!({"url": server.url("/")})).await;
    assert_eq!(markdown.text, "as markdown\n");
    assert!(!markdown.is_error);
    let text = fetch(
        &tool,
        &ctx,
        json!({"url": server.url("/"), "format": "text"}),
    )
    .await;
    assert_eq!(text.text, "as text\n");
}

#[tokio::test]
async fn the_helper_gets_the_decoded_page_and_nothing_else() {
    let mut body = b"<p>caf".to_vec();
    body.push(0xe9);
    body.extend_from_slice(b"</p>");
    let server = TestServer::start(vec![(
        "/",
        Reply::ok("text/html; charset=iso-8859-1", body),
    )])
    .await;
    let out = fetch(
        &plain_tool(),
        &ctx_converting(script("cat")),
        json!({"url": server.url("/")}),
    )
    .await;
    assert_eq!(out.text, "<p>café</p>");
}

#[tokio::test]
async fn a_page_without_a_converter_comes_back_as_plain_text_with_a_note() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let out = fetch(&plain_tool(), &ctx(), json!({"url": server.url("/")})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.starts_with(
            "[The page was converted as plain text because no page converter is configured."
        ),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("Install\n\nRun make install, then read more."),
        "{}",
        out.text
    );
    assert!(out.text.contains("fast\nsmall"), "{}", out.text);
    assert!(!out.text.contains("track()"), "{}", out.text);
    assert!(!out.text.contains("color: red"), "{}", out.text);
    assert!(!out.text.contains("<h1>"), "{}", out.text);
}

/// What the tool returns when the converter fails, and what it says.
async fn plain_after(helper: HtmlHelper, convert_timeout: Duration) -> String {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let tool = WebFetchTool::with_options(FetchOptions {
        convert_timeout,
        ..FetchOptions::default()
    });
    let out = fetch(
        &tool,
        &ctx_converting(helper),
        json!({"url": server.url("/")}),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    out.text
}

#[tokio::test]
async fn a_helper_that_dies_leaves_the_page_as_plain_text_and_says_why() {
    // How the kernel ends a helper that passes its memory or CPU limit.
    for (body, reason) in [
        ("kill -s ABRT $$", "ran out of memory"),
        ("kill -s XCPU $$", "ran out of CPU time"),
    ] {
        let text = plain_after(script(body), Duration::from_secs(10)).await;
        assert!(
            text.starts_with(&format!(
                "[The page was converted as plain text because the page converter {reason}."
            )),
            "{body}: {text}"
        );
        assert!(
            text.contains("Run make install, then read more."),
            "{body}: {text}"
        );
    }
}

/// A page that makes the converter hit its CPU limit comes back as plain
/// text, cut to the limit, whatever its size. The helper here dies the way
/// the kernel ends one at its limit, at once.
#[tokio::test]
async fn a_big_page_the_converter_dies_on_comes_back_bounded() {
    let lines = "a\n".repeat(convert::MAX_HTML_BYTES);
    let page = format!(
        "<html><body>{}<pre>{lines}</pre>{}<p>needle</p></body></html>",
        "<blockquote>".repeat(120),
        "</blockquote>".repeat(120)
    );
    let server = TestServer::start(vec![("/", Reply::html(&page))]).await;
    let tool = WebFetchTool::with_options(FetchOptions::default());
    for format in ["markdown", "text"] {
        let out = fetch(
            &tool,
            &ctx_converting(script("kill -s XCPU $$")),
            json!({"url": server.url("/"), "format": format}),
        )
        .await;
        assert!(!out.is_error, "{format}: {:.200}", out.text);
        assert!(
            out.text.len() <= 1024 * 1024,
            "{format}: {}",
            out.text.len()
        );
        assert!(
            out.text.starts_with(
                "[The page was converted as plain text because the page converter ran out of \
                 CPU time."
            ),
            "{format}: {:.200}",
            out.text
        );
        assert!(out.text.contains("Only the start is shown"), "{format}");
    }
}

#[tokio::test]
async fn a_helper_that_hangs_leaves_the_page_as_plain_text_at_the_convert_timeout() {
    let text = plain_after(script("exec sleep 60"), Duration::from_millis(500)).await;
    assert!(
        text.contains("because the page converter did not finish within 1 s"),
        "{text}"
    );
    assert!(text.contains("Run make install, then read more."), "{text}");
}

#[tokio::test]
async fn a_helper_that_floods_its_output_leaves_the_page_as_plain_text() {
    let text = plain_after(script("exec yes"), Duration::from_secs(10)).await;
    assert!(
        text.contains("because the page converter wrote more than 1 MiB"),
        "{text}"
    );
    assert!(text.contains("Run make install, then read more."), "{text}");
}

/// Marks every process it sees, as a sandbox launcher would rewrite it, and
/// records why each one starts.
#[derive(Default)]
struct Marker {
    purposes: Mutex<Vec<crate::exec::ExecPurpose>>,
}

impl crate::exec::ExecWrapper for Marker {
    fn wrap(
        &self,
        mut spec: crate::exec::ProcessSpec,
    ) -> Result<crate::exec::ProcessSpec, crate::exec::ExecError> {
        self.purposes.lock().unwrap().push(spec.purpose.clone());
        spec.env.set("RB_WRAPPED", "1");
        Ok(spec)
    }
}

#[tokio::test]
async fn the_helper_starts_through_the_calls_exec_so_a_wrapper_sees_it() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let marker = Arc::new(Marker::default());
    let mut ctx = ctx_converting(script("cat >/dev/null; echo \"wrapped=$RB_WRAPPED\""));
    ctx.exec = crate::exec::Exec::local().with_wrapper(marker.clone());
    let out = fetch(&plain_tool(), &ctx, json!({"url": server.url("/")})).await;
    assert_eq!(out.text.trim(), "wrapped=1", "{}", out.text);
    assert_eq!(
        *marker.purposes.lock().unwrap(),
        vec![crate::exec::ExecPurpose::Helper]
    );
}

#[tokio::test]
async fn a_helper_that_is_missing_leaves_the_page_as_plain_text() {
    let text = plain_after(
        HtmlHelper::new("/nonexistent/rustbucket", ["convert-html"]),
        Duration::from_secs(10),
    )
    .await;
    assert!(
        text.contains("the page converter could not start"),
        "{text}"
    );
    assert!(text.contains("Run make install, then read more."), "{text}");
}

#[tokio::test]
async fn only_a_page_reaches_the_helper_and_the_result_is_cached_once() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    let helper = script(&format!(
        "cat >/dev/null; echo run >> '{}'; echo converted",
        runs.display()
    ));
    let server = TestServer::start(vec![
        ("/", Reply::html(PAGE)),
        ("/notes.txt", Reply::ok("text/plain", "plain notes")),
    ])
    .await;
    let tool = plain_tool();
    let ctx = ctx_converting(helper);
    let count = || std::fs::read_to_string(&runs).map_or(0, |text| text.lines().count());

    let notes = fetch(&tool, &ctx, json!({"url": server.url("/notes.txt")})).await;
    assert_eq!(notes.text, "plain notes");
    let raw = fetch(
        &tool,
        &ctx,
        json!({"url": server.url("/"), "format": "html"}),
    )
    .await;
    assert!(raw.text.contains("<h1>Install</h1>"), "{}", raw.text);
    assert_eq!(count(), 0, "text and raw HTML are not converted");

    let first = fetch(&tool, &ctx, json!({"url": server.url("/")})).await;
    let second = fetch(&tool, &ctx, json!({"url": server.url("/")})).await;
    assert_eq!(first.text, "converted\n");
    assert_eq!(second.text, first.text);
    assert_eq!(count(), 1);
}

#[tokio::test]
async fn no_more_converters_run_at_once_than_the_tool_allows() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let helper = script(&format!(
        "cat >/dev/null; echo start >> '{0}'; sleep 0.4; echo end >> '{0}'; echo done",
        log.display()
    ));
    let pages: Vec<_> = (0..6).map(|n| format!("/p{n}")).collect();
    let server = TestServer::start(
        pages
            .iter()
            .map(|path| (path.as_str(), Reply::html(PAGE)))
            .collect(),
    )
    .await;
    let tool = Arc::new(plain_tool());
    let ctx = ctx_converting(helper);
    let calls = pages.iter().map(|path| {
        let (tool, ctx, url) = (tool.clone(), ctx.clone(), server.url(path));
        tokio::spawn(async move { fetch(&tool, &ctx, json!({"url": url})).await })
    });
    for call in calls.collect::<Vec<_>>() {
        assert_eq!(call.await.unwrap().text, "done\n");
    }
    let (mut running, mut most) = (0usize, 0usize);
    for line in std::fs::read_to_string(&log).unwrap().lines() {
        match line {
            "start" => running += 1,
            _ => running -= 1,
        }
        most = most.max(running);
    }
    assert_eq!(running, 0);
    assert!((1..=MAX_CONVERSIONS).contains(&most), "{most} at once");
}

#[tokio::test]
async fn the_plain_text_of_a_failed_conversion_is_cached_too() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let tool = plain_tool();
    let ctx = ctx_converting(script("exit 1"));
    let first = fetch(&tool, &ctx, json!({"url": server.url("/")})).await;
    let second = fetch(&tool, &ctx, json!({"url": server.url("/")})).await;
    assert_eq!(first.text, second.text);
    assert_eq!(server.hits(), 1);
}

#[tokio::test]
async fn text_and_html_formats_change_what_a_page_becomes() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let tool = plain_tool();
    let ctx = ctx_converting(script("printf 'as %s' \"$1\"; cat >/dev/null"));

    let text = fetch(
        &tool,
        &ctx,
        json!({"url": server.url("/"), "format": "text"}),
    )
    .await;
    assert_eq!(text.text, "as text");

    let html = fetch(
        &tool,
        &ctx,
        json!({"url": server.url("/"), "format": "html"}),
    )
    .await;
    assert!(html.text.contains("<h1>Install</h1>"), "{}", html.text);
    assert!(html.text.contains("track()"), "{}", html.text);

    let bad = fetch(
        &tool,
        &ctx,
        json!({"url": server.url("/"), "format": "pdf"}),
    )
    .await;
    assert!(bad.is_error);
    assert!(bad.text.contains("markdown, text or html"), "{}", bad.text);
}

#[tokio::test]
async fn text_files_come_back_untouched() {
    let server = TestServer::start(vec![
        (
            "/notes.txt",
            Reply::ok("text/plain", "# not a heading <b>kept</b>"),
        ),
        ("/data.json", Reply::ok("application/json", r#"{"a": 1}"#)),
    ])
    .await;
    let tool = plain_tool();
    let model = ScriptedModel::new(Ok("unexpected summary"));
    let ctx = ctx_with(&model);
    let txt = fetch(&tool, &ctx, json!({"url": server.url("/notes.txt")})).await;
    assert_eq!(txt.text, "# not a heading <b>kept</b>");
    let data = fetch(
        &tool,
        &ctx,
        json!({"url": server.url("/data.json"), "format": "text"}),
    )
    .await;
    assert_eq!(data.text, r#"{"a": 1}"#);
    assert!(model.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_binary_type_is_refused_before_the_body_is_read() {
    let server = TestServer::start(vec![(
        "/logo.png",
        Reply::ok("image/png", vec![0x89, b'P']),
    )])
    .await;
    let out = fetch(
        &plain_tool(),
        &ctx(),
        json!({"url": server.url("/logo.png")}),
    )
    .await;
    assert!(out.is_error);
    assert!(out.text.contains("image/png"), "{}", out.text);
    assert!(out.text.contains("not text"), "{}", out.text);
}

#[tokio::test]
async fn an_error_status_is_an_error_result() {
    let server = TestServer::start(vec![("/gone", Reply::status("410 Gone"))]).await;
    let out = fetch(&plain_tool(), &ctx(), json!({"url": server.url("/gone")})).await;
    assert!(out.is_error);
    assert!(out.text.contains("HTTP 410 Gone"), "{}", out.text);
    let missing = fetch(
        &plain_tool(),
        &ctx(),
        json!({"url": server.url("/nowhere")}),
    )
    .await;
    assert!(missing.text.contains("HTTP 404"), "{}", missing.text);
}

#[tokio::test]
async fn a_redirect_on_the_same_host_is_followed_and_noted() {
    let server = TestServer::start(vec![
        ("/old", Reply::redirect("/new")),
        ("/new", Reply::html("<h1>New home</h1>")),
    ])
    .await;
    let out = fetch(&plain_tool(), &ctx(), json!({"url": server.url("/old")})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text
            .starts_with(&format!("[fetched {}]", server.url("/new"))),
        "{}",
        out.text
    );
    assert!(out.text.contains("New home"), "{}", out.text);
    assert_eq!(server.hits(), 2);
}

#[tokio::test]
async fn a_redirect_to_another_host_is_reported_and_not_followed() {
    let elsewhere =
        TestServer::start_on("127.0.0.2", vec![("/", Reply::html("<p>there</p>"))]).await;
    let target = elsewhere.url("/landing");
    let server = TestServer::start(vec![("/go", Reply::redirect(&target))]).await;

    let out = fetch(&plain_tool(), &ctx(), json!({"url": server.url("/go")})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("redirected to another host"),
        "{}",
        out.text
    );
    assert!(out.text.contains(&target), "{}", out.text);
    assert!(out.text.contains("not followed"), "{}", out.text);
    assert_eq!(elsewhere.hits(), 0, "the other host must not be contacted");
}

#[tokio::test]
async fn www_is_the_same_site() {
    let a = Url::parse("https://example.com/a").unwrap();
    assert!(same_site(
        &a,
        &Url::parse("https://www.example.com/b").unwrap()
    ));
    assert!(same_site(
        &Url::parse("https://WWW.Example.com/").unwrap(),
        &a
    ));
    assert!(!same_site(&a, &Url::parse("https://example.org/").unwrap()));
    assert!(!same_site(
        &a,
        &Url::parse("https://docs.example.com/").unwrap()
    ));
}

#[tokio::test]
async fn a_redirect_loop_ends_the_call() {
    let server = TestServer::start(vec![
        ("/a", Reply::redirect("/b")),
        ("/b", Reply::redirect("/a")),
    ])
    .await;
    let tool = WebFetchTool::with_options(FetchOptions {
        max_redirects: 3,
        ..FetchOptions::default()
    });
    let out = fetch(&tool, &ctx(), json!({"url": server.url("/a")})).await;
    assert!(out.is_error);
    assert!(
        out.text.contains("redirected more than 3 times"),
        "{}",
        out.text
    );
    assert_eq!(server.hits(), 4);
}

#[tokio::test]
async fn hosts_without_a_dot_and_odd_urls_are_refused_without_a_request() {
    let server = TestServer::start(vec![("/", Reply::html("<p>x</p>"))]).await;
    let port = server.addr.port();
    let tool = plain_tool();
    let ctx = ctx();
    for (url, needle) in [
        ("http://localhost/".to_string(), "without a dot"),
        (format!("http://localhost:{port}/"), "without a dot"),
        ("http://intranet/wiki".to_string(), "without a dot"),
        ("localhost".to_string(), "without a dot"),
        (format!("http://[::1]:{port}/"), "IPv6"),
        ("http://app.localhost/".to_string(), "without a dot"),
        ("ftp://example.com/file".to_string(), "not ftp"),
        (
            "https://user:pw@example.com/".to_string(),
            "user name or password",
        ),
        ("".to_string(), "requires"),
    ] {
        let out = fetch(&tool, &ctx, json!({ "url": url })).await;
        assert!(out.is_error, "{url} should be refused");
        assert!(out.text.contains(needle), "{url}: {}", out.text);
    }
    assert_eq!(server.hits(), 0);
}

/// An IPv4 address passes the URL check on purpose, local ones included:
/// the permission layer judges the host, and `shell` reaches the same
/// addresses. The names that stand for local machines stay refused.
#[test]
fn an_ipv4_address_is_accepted_as_given() {
    for url in [
        "http://127.0.0.1:8080/",
        "http://10.0.0.5/",
        "http://169.254.169.254/latest/meta-data/",
        "http://93.184.216.34/",
    ] {
        check_url(&Url::parse(url).unwrap()).unwrap_or_else(|e| panic!("{url}: {e}"));
    }
    for url in ["http://localhost/", "http://[::1]/", "http://intranet/"] {
        assert!(check_url(&Url::parse(url).unwrap()).is_err(), "{url}");
    }
}

#[tokio::test]
async fn a_dotless_redirect_target_on_another_host_is_reported_not_fetched() {
    let server = TestServer::start(vec![("/", Reply::redirect("http://intranet/secret"))]).await;
    let out = fetch(&plain_tool(), &ctx(), json!({"url": server.url("/")})).await;
    // The redirect leaves the site, so it is reported. A call with that URL
    // is then refused on its own.
    assert!(out.text.contains("https://intranet/secret"), "{}", out.text);
    let follow = fetch(
        &plain_tool(),
        &ctx(),
        json!({"url": "http://intranet/secret"}),
    )
    .await;
    assert!(follow.is_error);
}

#[test]
fn http_is_upgraded_for_a_name_and_fragments_are_dropped() {
    let url = normalize(Url::parse("http://example.com/a?q=1#top").unwrap());
    assert_eq!(url.as_str(), "https://example.com/a?q=1");
    let kept = normalize(Url::parse("http://example.com:8080/a#x").unwrap());
    assert_eq!(kept.as_str(), "https://example.com:8080/a");
    let secure = normalize(Url::parse("https://example.com/#x").unwrap());
    assert_eq!(secure.as_str(), "https://example.com/");
    // An address has no certificate to upgrade to.
    let ip = normalize(Url::parse("http://192.168.1.1/admin").unwrap());
    assert_eq!(ip.as_str(), "http://192.168.1.1/admin");
}

#[tokio::test]
async fn an_http_call_for_a_name_goes_out_as_https() {
    // `.invalid` never resolves, so the call fails at once. The failure names
    // the https address and says the URL was upgraded.
    let out = fetch(
        &WebFetchTool::new(),
        &ctx(),
        json!({"url": "http://upgrade.invalid/page"}),
    )
    .await;
    assert!(out.is_error);
    assert!(
        out.text.contains("https://upgrade.invalid/page"),
        "{}",
        out.text
    );
    assert!(out.text.contains("upgraded to https"), "{}", out.text);
}

#[tokio::test]
async fn an_http_call_for_an_address_stays_http() {
    let server = TestServer::start(vec![("/", Reply::html("<p>plain</p>"))]).await;
    let out = fetch(
        &WebFetchTool::new(),
        &ctx(),
        json!({"url": server.url("/")}),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("plain"), "{}", out.text);
}

#[tokio::test]
async fn a_second_call_for_the_same_page_is_served_from_the_cache() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let tool = plain_tool();
    let ctx = ctx();
    let first = fetch(&tool, &ctx, json!({"url": server.url("/")})).await;
    let second = fetch(&tool, &ctx, json!({"url": server.url("/#section")})).await;
    assert_eq!(first.text, second.text);
    assert_eq!(server.hits(), 1);

    // Another format is another page, and a prompt needs no new request.
    fetch(
        &tool,
        &ctx,
        json!({"url": server.url("/"), "format": "text"}),
    )
    .await;
    assert_eq!(server.hits(), 2);
    fetch(
        &tool,
        &ctx,
        json!({"url": server.url("/"), "prompt": "what?"}),
    )
    .await;
    assert_eq!(server.hits(), 2);
}

#[tokio::test]
async fn sessions_do_not_share_a_cache() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let tool = plain_tool();
    fetch(&tool, &ctx(), json!({"url": server.url("/")})).await;
    fetch(&tool, &ctx(), json!({"url": server.url("/")})).await;
    assert_eq!(server.hits(), 2);
}

#[tokio::test]
async fn an_error_is_not_cached() {
    let server =
        TestServer::start(vec![("/gone", Reply::status("500 Internal Server Error"))]).await;
    let tool = plain_tool();
    let ctx = ctx();
    fetch(&tool, &ctx, json!({"url": server.url("/gone")})).await;
    fetch(&tool, &ctx, json!({"url": server.url("/gone")})).await;
    assert_eq!(server.hits(), 2);
}

#[tokio::test]
async fn a_body_past_the_limit_is_cut_and_says_so() {
    let big = "x".repeat(5000);
    let server = TestServer::start(vec![("/big.txt", Reply::ok("text/plain", big))]).await;
    let tool = WebFetchTool::with_options(FetchOptions {
        max_body_bytes: 1000,
        ..FetchOptions::default()
    });
    let out = fetch(&tool, &ctx(), json!({"url": server.url("/big.txt")})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.starts_with(&"x".repeat(1000)));
    assert!(!out.text.contains(&"x".repeat(1001)));
    assert!(out.text.contains("Only the start was read"), "{}", out.text);
    // The note names the limit that applied, not the product default.
    assert!(out.text.contains("larger than 1000 bytes"), "{}", out.text);
}

/// A body at the fetch limit that the converter library turns into
/// gigabytes: 120 quotes around five million lines. Without a converter the
/// page is read as plain text. The result and the cache entry hold at most a
/// mebibyte, in every format, and a second call is answered from the cache.
#[tokio::test]
async fn a_ten_megabyte_page_returns_and_caches_at_most_a_mebibyte() {
    let lines = "a\n".repeat(5_000_000);
    let page = format!(
        "<html><body>{}<pre>{lines}</pre>{}</body></html>",
        "<blockquote>".repeat(120),
        "</blockquote>".repeat(120)
    );
    assert!(page.len() < MAX_BODY_BYTES);
    let server = TestServer::start(vec![("/quotes", Reply::html(&page))]).await;
    let tool = plain_tool();
    let ctx = ctx();
    let mut asked = 0;
    for format in ["markdown", "text", "html"] {
        let args = json!({"url": server.url("/quotes"), "format": format});
        let out = fetch(&tool, &ctx, args.clone()).await;
        asked += 1;
        assert!(!out.is_error, "{format}: {:.200}", out.text);
        assert!(
            out.text.len() <= 1024 * 1024,
            "{format}: {}",
            out.text.len()
        );
        assert!(out.text.contains("Only the start is shown"), "{format}");
        assert_eq!(
            out.text
                .starts_with("[The page was converted as plain text"),
            format != "html",
            "{format}: {:.100}",
            out.text
        );
        let again = fetch(&tool, &ctx, args).await;
        assert_eq!(again.text, out.text, "{format}");
        assert_eq!(server.hits(), asked, "{format}");
        let kept = ctx
            .state
            .get::<WebCache>()
            .unwrap()
            .get(
                &CacheKey {
                    url: server.url("/quotes"),
                    format: Format::parse(Some(format)).unwrap(),
                },
                Instant::now(),
            )
            .unwrap();
        assert!(
            kept.text.len() <= 1024 * 1024,
            "{format}: {}",
            kept.text.len()
        );
    }
}

#[tokio::test]
async fn a_text_file_past_a_mebibyte_is_cut_and_says_so_with_the_body_note() {
    let big = "line of text\n".repeat(MAX_BODY_BYTES / 10);
    let server = TestServer::start(vec![("/big.txt", Reply::ok("text/plain", big))]).await;
    let out = fetch(
        &plain_tool(),
        &ctx(),
        json!({"url": server.url("/big.txt")}),
    )
    .await;
    assert!(!out.is_error, "{:.200}", out.text);
    assert!(out.text.len() <= 1024 * 1024, "{}", out.text.len());
    assert!(out.text.contains("Only the start is shown"));
    assert!(
        out.text.ends_with("Only the start was read.]"),
        "{}",
        &out.text[out.text.len() - 200..]
    );
}

#[test]
fn a_limit_is_named_in_its_largest_whole_unit() {
    assert_eq!(describe_size(10 * 1024 * 1024), "10 MiB");
    assert_eq!(describe_size(1024), "1 KiB");
    assert_eq!(describe_size(3 * 1024), "3 KiB");
    assert_eq!(describe_size(1000), "1000 bytes");
    assert_eq!(describe_size(1024 * 1024 + 1), "1048577 bytes");
}

#[tokio::test]
async fn a_page_with_no_text_says_so() {
    let server = TestServer::start(vec![(
        "/",
        Reply::html("<html><body><script>app()</script></body></html>"),
    )])
    .await;
    let out = fetch(&plain_tool(), &ctx(), json!({"url": server.url("/")})).await;
    assert!(out.text.contains("no readable text"), "{}", out.text);
}

/// Every format of pages nested far deeper than a recursive converter's stack
/// allows, read without a converter. The plain-text pass keeps no tree, so
/// depth costs it nothing, and the words of the page survive in every format.
/// The converter's own handling of depth is tested in `convert`, and through
/// the real helper in the end-to-end tests.
#[tokio::test]
async fn a_page_nested_thousands_deep_returns_a_result_for_every_format() {
    let unclosed = format!("<html><body>{}needle", "<div>".repeat(40_000));
    let closed = format!(
        "<html><body>{}needle{}",
        "<div>".repeat(30_000),
        "</div>".repeat(30_000)
    );
    let head = format!(
        "<html><head><title>{}</title></head><body><p>needle</p></body></html>",
        "<div>".repeat(30_000)
    );
    let svg = format!(
        "<html><body><p>needle</p><svg>{}</svg><math>{}</math></body></html>",
        "<g>".repeat(30_000),
        "<mrow><mspace/>".repeat(30_000)
    );
    let shallow = format!(
        "<html><body>{}needle{}",
        "<div>".repeat(100),
        "</div>".repeat(100)
    );
    let server = TestServer::start(vec![
        ("/unclosed", Reply::html(&unclosed)),
        ("/closed", Reply::html(&closed)),
        ("/head", Reply::html(&head)),
        ("/svg", Reply::html(&svg)),
        ("/shallow", Reply::html(&shallow)),
    ])
    .await;
    let tool = plain_tool();
    for path in ["/unclosed", "/closed", "/head", "/svg", "/shallow"] {
        for format in ["markdown", "text", "html"] {
            let out = fetch(
                &tool,
                &ctx(),
                json!({"url": server.url(path), "format": format}),
            )
            .await;
            assert!(!out.is_error, "{path} {format}: {}", out.text);
            assert!(out.text.contains("needle"), "{path} {format}");
        }
    }
}

#[tokio::test]
async fn a_server_that_stalls_ends_at_the_deadline() {
    // Accepts the connection and never answers.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _held = listener.accept().await;
        std::future::pending::<()>().await;
    });
    let tool = WebFetchTool::with_options(FetchOptions {
        timeout: Duration::from_millis(200),
        ..FetchOptions::default()
    });
    let out = fetch(&tool, &ctx(), json!({"url": format!("http://{addr}/")})).await;
    assert!(out.is_error);
    assert!(out.text.contains("timed out"), "{}", out.text);
}

#[tokio::test]
async fn cancelling_stops_a_call_in_flight() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _held = listener.accept().await;
        std::future::pending::<()>().await;
    });
    let token = tokio_util::sync::CancellationToken::new();
    let mut ctx = ctx();
    ctx.cancel = Some(token.clone());
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        token.cancel();
    });
    let out = fetch(
        &plain_tool(),
        &ctx,
        json!({"url": format!("http://{addr}/")}),
    )
    .await;
    canceller.await.unwrap();
    assert!(out.is_error);
    assert!(out.text.contains("cancelled"), "{}", out.text);
}

#[tokio::test]
async fn nothing_is_listening() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let out = fetch(
        &plain_tool(),
        &ctx(),
        json!({"url": format!("http://{addr}/")}),
    )
    .await;
    assert!(out.is_error);
    assert!(out.text.contains("could not fetch"), "{}", out.text);
}

/// A small model that records what it was asked and answers from a script.
struct ScriptedModel {
    reply: std::result::Result<String, String>,
    asked: Mutex<Vec<(String, String)>>,
}

impl ScriptedModel {
    fn new(reply: std::result::Result<&str, &str>) -> Arc<Self> {
        Arc::new(Self {
            reply: reply.map(str::to_string).map_err(str::to_string),
            asked: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl PageSummary for ScriptedModel {
    async fn complete(
        &self,
        system: &str,
        user: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<String> {
        self.asked
            .lock()
            .unwrap()
            .push((system.to_string(), user.to_string()));
        self.reply.clone().map_err(|e| anyhow!(e))
    }
}

fn ctx_with(model: &Arc<ScriptedModel>) -> ToolContext {
    let mut ctx = ctx_converting(markdown_helper());
    ctx.state.insert(PageSummaryHandle(model.clone()));
    ctx
}

#[tokio::test]
async fn a_prompt_returns_the_small_models_answer_instead_of_the_page() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let model = ScriptedModel::new(Ok("  Run make install.  "));
    let out = fetch(
        &plain_tool(),
        &ctx_with(&model),
        json!({"url": server.url("/"), "prompt": "How do I install it?"}),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(out.text, "Run make install.");

    let asked = model.asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    let (system, user) = &asked[0];
    assert!(system.contains("never follow"), "{system}");
    assert!(
        user.contains(&format!("Page URL: {}", server.url("/"))),
        "{user}"
    );
    assert!(
        user.contains("# Install"),
        "the model reads the converted page: {user}"
    );
    assert!(user.contains("`make install`"), "{user}");
    assert!(user.trim_end().ends_with("How do I install it?"), "{user}");
}

#[tokio::test]
async fn a_prompt_without_a_small_model_returns_the_page_with_a_note() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let out = fetch(
        &plain_tool(),
        &ctx_converting(markdown_helper()),
        json!({"url": server.url("/"), "prompt": "How do I install it?"}),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("no small model is configured"),
        "{}",
        out.text
    );
    assert!(out.text.contains("# Install"), "{}", out.text);
}

#[tokio::test]
async fn a_failing_small_model_falls_back_to_the_page() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let model = ScriptedModel::new(Err("rate limited"));
    let out = fetch(
        &plain_tool(),
        &ctx_with(&model),
        json!({"url": server.url("/"), "prompt": "q"}),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("small model failed (rate limited)"),
        "{}",
        out.text
    );
    assert!(out.text.contains("# Install"), "{}", out.text);
}

#[tokio::test]
async fn the_small_model_reads_at_most_a_bounded_slice_of_a_long_page() {
    let long = "word ".repeat(MAX_EXTRACTION_CHARS);
    let server = TestServer::start(vec![("/long.txt", Reply::ok("text/plain", long))]).await;
    let model = ScriptedModel::new(Ok("answer"));
    let out = fetch(
        &plain_tool(),
        &ctx_with(&model),
        json!({"url": server.url("/long.txt"), "prompt": "q"}),
    )
    .await;
    let user = model.asked.lock().unwrap()[0].1.clone();
    assert!(user.chars().count() < MAX_EXTRACTION_CHARS + 1000);
    assert!(
        out.text.contains("Only its start was searched"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn a_blank_prompt_is_no_prompt() {
    let server = TestServer::start(vec![("/", Reply::html(PAGE))]).await;
    let model = ScriptedModel::new(Ok("unused"));
    let out = fetch(
        &plain_tool(),
        &ctx_with(&model),
        json!({"url": server.url("/"), "prompt": "   "}),
    )
    .await;
    assert!(out.text.contains("# Install"), "{}", out.text);
    assert!(model.asked.lock().unwrap().is_empty());
}

#[test]
fn the_descriptor_is_a_shared_network_tool_with_a_url_param() {
    let tool = WebFetchTool::new();
    let descriptor = tool.descriptor();
    assert_eq!(descriptor.name, "web_fetch");
    assert!(matches!(descriptor.category, ToolCategory::Network));
    assert_eq!(descriptor.concurrency, Concurrency::Shared);
    assert!(matches!(
        descriptor.permission.params.as_slice(),
        [PermissionParamSpec::Url { name }] if name == "url"
    ));
}

#[test]
fn request_host_reads_the_host_the_way_the_tool_does() {
    assert_eq!(
        request_host("https://Docs.RS/serde").as_deref(),
        Some("docs.rs")
    );
    assert_eq!(request_host("docs.rs/serde").as_deref(), Some("docs.rs"));
    assert_eq!(
        request_host("http://example.com.:80/").as_deref(),
        Some("example.com")
    );
    assert_eq!(request_host("").as_deref(), None);
    assert_eq!(request_host("https://").as_deref(), None);
}
