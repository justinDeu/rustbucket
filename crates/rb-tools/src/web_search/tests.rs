use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

// Capture the actual JSON body, including every byte the tool sends to
// the provider. Never use the caller's key or an external endpoint.
async fn fixture(status: &str, body: String) -> (String, tokio::task::JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = format!("http://{}/search", listener.local_addr().unwrap());
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let request = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut input = BufReader::new(socket);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(input.read_line(&mut head).await.unwrap() > 0);
        }
        let head = head.to_ascii_lowercase();
        let n = head
            .lines()
            .find_map(|s| s.strip_prefix("content-length: "))
            .unwrap_or("0")
            .parse()
            .unwrap();
        let mut sent = vec![0; n];
        input.read_exact(&mut sent).await.unwrap();
        input
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        (
            head,
            if n == 0 {
                Value::Null
            } else {
                serde_json::from_slice(&sent).unwrap()
            },
        )
    });
    (endpoint, request)
}

#[tokio::test]
async fn sends_only_the_approved_query_and_returns_verifiable_sources() {
    let query = "What changed in the latest parser release?";
    let (page, article) = fixture(
        "200 OK",
        json!({"release":"2.8", "notes":"The parser now accepts inline arrays."}).to_string(),
    )
    .await;
    let body = json!({"web":{"results":[
        {"title":"bad","url":"file:///etc/hosts"},
        {"title":"bad","url":"https://user:secret@example.com/"},
        {"title":"Parser 2.8","url":page,"description":"New parser features."},
        {"title":"duplicate","url":page},
        {"title":"more","url":"https://example.com/", "description":"é".repeat(700)},
        {"title":"past cap","url":"https://example.org/"}
    ]}});
    let (endpoint, request) = fixture("200 OK", body.to_string()).await;
    let dir = rb_testing::TestDir::new();
    std::fs::write(dir.join("secret.txt"), "never send").unwrap();
    let ctx = ToolContext::new(dir.to_path_buf());
    let tool = WebSearchTool::default();
    let result = tool
        .execute(
            json!({"query":query,"count":2}),
            &ctx,
            &endpoint,
            Some("test-key"),
        )
        .await
        .unwrap();
    let (head, sent) = request.await.unwrap();
    assert!(head.starts_with("post /search http/1.1"));
    assert!(head.contains("x-subscription-token: test-key\r\n"));
    assert_eq!(
        sent,
        json!({"q":query, "count":2, "result_filter":["web"],"text_decorations":false})
    );
    let result: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(result["results"].as_array().unwrap().len(), 2);
    assert_eq!(
        result["results"][0],
        json!({"title":"Parser 2.8","url":page,"snippet":"New parser features."})
    );
    assert_eq!(
        result["results"][1]["snippet"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        500
    );

    // Search alone did not open a page. A separate web_fetch can verify
    // the release without forwarding the search provider's credentials.
    assert!(!article.is_finished());
    let fetched = crate::web_fetch::WebFetchTool::new()
        .run(json!({"url":result["results"][0]["url"]}), &ctx)
        .await;
    assert!(!fetched.is_error, "{}", fetched.text);
    assert!(
        fetched
            .text
            .contains("The parser now accepts inline arrays.")
    );
    let (head, _) = article.await.unwrap();
    assert!(head.starts_with("get /search http/1.1"));
    assert!(!head.contains("x-subscription-token"));
}

#[tokio::test]
async fn errors_do_not_expose_credentials_or_follow_redirects() {
    let ctx = ToolContext::new(".");
    let tool = WebSearchTool::default();
    for (status, body, expected) in [
        ("401 Unauthorized", "secret-key".into(), "HTTP 401"),
        ("429 Too Many Requests", "private query".into(), "HTTP 429"),
        (
            "302 Found\r\nLocation: http://127.0.0.1:1/leak",
            String::new(),
            "HTTP 302",
        ),
        ("200 OK", "not JSON".into(), "invalid"),
        ("200 OK", "x".repeat(MAX_BODY + 1), "1 MiB"),
    ] {
        let (endpoint, request) = fixture(status, body).await;
        let error = tool
            .execute(
                json!({"query":"private query"}),
                &ctx,
                &endpoint,
                Some("secret-key"),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("secret-key") && !error.contains("private query"));
        let (_, body) = request.await.unwrap();
        assert_eq!(body["count"], 5);
    }
}

#[tokio::test]
async fn refuses_bad_input_missing_credentials_and_cancelled_calls_before_io() {
    let mut ctx = ToolContext::new(".");
    let tool = WebSearchTool::default();
    let endpoint = "http://127.0.0.1:1/";
    for args in [
        json!({}),
        json!({"query":" "}),
        json!({"query":"a\nb"}),
        json!({"query":"a".repeat(601)}),
        json!({"query":"a ".repeat(76)}),
        json!({"query":"ok","count":0}),
        json!({"query":"ok","count":11}),
        json!({"query":"ok","count":"2"}),
        json!({"query":"ok","url":"https://example.com/"}),
    ] {
        assert!(
            tool.execute(args, &ctx, endpoint, Some("test-key"))
                .await
                .is_err()
        );
    }
    let args = json!({"query":"query"});
    let err = tool
        .execute(args.clone(), &ctx, endpoint, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains(API_KEY));
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    ctx.cancel = Some(token);
    assert!(
        tool.execute(args, &ctx, endpoint, Some("test-key"))
            .await
            .unwrap_err()
            .to_string()
            .contains("cancelled")
    );
    assert!(tool.client.get().is_none());
}

#[test]
fn distinguishes_an_empty_search_from_a_broken_response() {
    assert_eq!(
        results(br#"{"query":{"original":"nothing"}}"#, 5).unwrap(),
        r#"{"results":[]}"#
    );
    assert!(results(br#"{"error":"unknown"}"#, 5).is_err());
}
