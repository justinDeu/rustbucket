//! The client against a legacy and a modern server, in-process.

use crate::support::{Era, Harness, eventually};
use rb_mcp::McpEvent;
use rb_schema::ipc::McpServerState;
use rb_tools::live_output::LiveDelta;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// One test per era for each scenario.
macro_rules! both_eras {
    ($($scenario:ident),* $(,)?) => {$(
        mod $scenario {
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn legacy() {
                super::$scenario(super::Era::Legacy).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn modern() {
                super::$scenario(super::Era::Modern).await
            }
        }
    )*};
}

/// [`both_eras!`] on the runtime's virtual clock: time moves only when every
/// task waits, so a limit is judged against the server's own pauses and never
/// against how fast the machine runs the test.
macro_rules! both_eras_on_virtual_time {
    ($($scenario:ident),* $(,)?) => {$(
        mod $scenario {
            #[tokio::test(start_paused = true)]
            async fn legacy() {
                super::$scenario(super::Era::Legacy).await
            }

            #[tokio::test(start_paused = true)]
            async fn modern() {
                super::$scenario(super::Era::Modern).await
            }
        }
    )*};
}

both_eras_on_virtual_time!(
    progress_streams_and_resets_the_idle_timeout,
    silence_past_the_idle_limit_ends_the_call,
);

both_eras!(
    the_era_is_detected,
    every_page_of_tools_is_listed_under_session_names,
    a_call_returns_the_text,
    is_error_reaches_the_model_as_an_error,
    a_protocol_error_is_a_tool_error,
    cancel_reaches_the_server,
    a_server_exiting_mid_call_fails_the_call_and_restarts_on_the_next,
    restarts_stop_after_three_in_a_minute,
    a_list_change_is_fetched_for_the_next_turn,
    elicitation_is_declined_with_a_notice,
    elicitation_reaches_the_elicitor_and_its_answer_the_server,
    prompts_and_resources_are_listed_and_read,
    roots_are_the_session_directories,
    binary_reads_and_prompts_keep_their_own_files,
);

async fn the_era_is_detected(era: Era) {
    let h = Harness::start(era).await;
    let info = h.info();
    assert_eq!(info.state, McpServerState::Ready, "{info:?}");
    let expected = match era {
        Era::Legacy => "2025-11-25",
        Era::Modern => "2026-07-28",
    };
    assert_eq!(info.protocol_version.as_deref(), Some(expected));
}

async fn every_page_of_tools_is_listed_under_session_names(era: Era) {
    let h = Harness::start(era).await;
    let names = h.tool_names();
    for name in [
        "mcp__test__echo",
        "mcp__test__steps",
        "mcp__test__crash",
        "mcp__test__files_read",
    ] {
        assert!(names.contains(&name.to_string()), "{name} in {names:?}");
    }
    // A tool whose input schema is not an object schema is left out.
    assert!(!names.iter().any(|n| n == "mcp__test__bad"));
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "tools come sorted by name");
    let echo = h.tool("mcp__test__echo");
    assert_eq!(echo.descriptor().description, "Echo the text back");
    assert_eq!(echo.descriptor().input_schema["type"], "object");
}

async fn a_call_returns_the_text(era: Era) {
    let h = Harness::start(era).await;
    let out = h.call("mcp__test__echo", json!({"text": "hi"})).await;
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.text, "echo: hi");
}

async fn is_error_reaches_the_model_as_an_error(era: Era) {
    let h = Harness::start(era).await;
    let out = h.call("mcp__test__fail", json!({})).await;
    assert!(out.is_error);
    assert_eq!(out.text, "it broke");
    assert_eq!(h.info().state, McpServerState::Ready);
}

async fn a_protocol_error_is_a_tool_error(era: Era) {
    let h = Harness::start(era).await;
    let out = h.call("mcp__test__boom", json!({})).await;
    assert!(out.is_error);
    assert!(out.text.contains("bad arguments"), "{}", out.text);
    assert_eq!(h.info().state, McpServerState::Ready);
}

async fn progress_streams_and_resets_the_idle_timeout(era: Era) {
    // Six steps of 150 ms: 900 ms in all, against an idle limit of 400 ms.
    let h = Harness::start_with(era, |o| o.idle_timeout = Duration::from_millis(400), |_| {}).await;
    let lines = Arc::new(Mutex::new(String::new()));
    let sink = lines.clone();
    let mut ctx = rb_tools::ToolContext::new("/work/project");
    ctx.progress = Some(Arc::new(move |delta: LiveDelta| {
        sink.lock().unwrap().push_str(&delta.text)
    }));
    let out = h.tool("mcp__test__steps").run(json!({}), &ctx).await;
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.text, "all steps done");
    let lines = lines.lock().unwrap().clone();
    assert!(lines.contains("progress 1/6: step 1"), "{lines}");
    assert!(lines.contains("progress 6/6: step 6"), "{lines}");
}

async fn silence_past_the_idle_limit_ends_the_call(era: Era) {
    let h = Harness::start_with(era, |o| o.idle_timeout = Duration::from_millis(300), |_| {}).await;
    let out = h.call("mcp__test__quiet", json!({})).await;
    assert!(out.is_error);
    assert!(
        out.text.contains("no answer and no progress"),
        "{}",
        out.text
    );
    // The hard limit of the entry holds whatever progress says.
    let h = Harness::start_with(era, |_| {}, |s| s.tool_timeout_ms = Some(300)).await;
    let out = h.call("mcp__test__steps", json!({})).await;
    assert!(out.is_error);
    assert!(out.text.contains("limit"), "{}", out.text);
}

async fn cancel_reaches_the_server(era: Era) {
    let h = Harness::start(era).await;
    let cancel = CancellationToken::new();
    let mut ctx = rb_tools::ToolContext::new("/work/project");
    ctx.cancel = Some(cancel.clone());
    let tool = h.tool("mcp__test__slow");
    let call = tokio::spawn(async move { tool.run(json!({}), &ctx).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    cancel.cancel();
    let out = call.await.unwrap();
    assert!(out.is_error);
    assert!(out.text.contains("cancelled"), "{}", out.text);
    assert!(
        eventually(|| h.seen.cancelled.load(Ordering::SeqCst)).await,
        "the server saw notifications/cancelled"
    );
    // The connection is still good.
    assert_eq!(
        h.call("mcp__test__echo", json!({"text": "x"})).await.text,
        "echo: x"
    );
}

async fn a_server_exiting_mid_call_fails_the_call_and_restarts_on_the_next(era: Era) {
    let h = Harness::start(era).await;
    let out = h.call("mcp__test__crash", json!({})).await;
    assert!(out.is_error);
    assert!(out.text.contains("stopped during the call"), "{}", out.text);
    assert!(
        eventually(|| h.info().state == McpServerState::Failed).await,
        "{:?}",
        h.info()
    );
    // Its tools stay offered: the next call starts it again.
    assert!(h.tool_names().contains(&"mcp__test__echo".to_string()));
    let out = h.call("mcp__test__echo", json!({"text": "back"})).await;
    assert_eq!(out.text, "echo: back", "{out:?}");
    assert_eq!(h.seen.launches.load(Ordering::SeqCst), 2);
    assert_eq!(h.info().state, McpServerState::Ready);
}

async fn restarts_stop_after_three_in_a_minute(era: Era) {
    let h = Harness::start(era).await;
    // A tool the running turn already holds.
    let echo = h.tool("mcp__test__echo");
    for _ in 0..4 {
        let out = h.call("mcp__test__crash", json!({})).await;
        assert!(out.is_error);
        assert!(eventually(|| h.info().state == McpServerState::Failed).await);
    }
    assert_eq!(
        h.seen.launches.load(Ordering::SeqCst),
        4,
        "one start, three restarts"
    );
    let out = echo
        .run(
            json!({"text": "x"}),
            &rb_tools::ToolContext::new("/work/project"),
        )
        .await;
    assert!(out.is_error);
    assert!(out.text.contains("3 times within a minute"), "{}", out.text);
    assert_eq!(h.seen.launches.load(Ordering::SeqCst), 4);
    assert!(
        h.tool_names().is_empty(),
        "a server that gave up offers no tools"
    );
    // The user can bring it back.
    h.session.reconnect("test").await.unwrap();
    h.session.settle(Duration::from_secs(5)).await;
    assert_eq!(
        h.call("mcp__test__echo", json!({"text": "y"})).await.text,
        "echo: y"
    );
}

async fn a_list_change_is_fetched_for_the_next_turn(era: Era) {
    let h = Harness::start(era).await;
    assert!(!h.tool_names().contains(&"mcp__test__added_one".to_string()));
    let out = h.call("mcp__test__grow", json!({"text": "one"})).await;
    assert_eq!(out.text, "grown");
    assert!(
        eventually(|| h.tool_names().contains(&"mcp__test__added_one".to_string())).await,
        "{:?}",
        h.tool_names()
    );
    let announced = h.events.lock().unwrap().iter().any(|e| {
        matches!(e, McpEvent::Status(info) if info.tools.contains(&"mcp__test__added_one".to_string()))
    });
    assert!(announced, "a status event carries the new list");
}

async fn elicitation_is_declined_with_a_notice(era: Era) {
    let h = Harness::start(era).await;
    let out = h.call("mcp__test__ask", json!({})).await;
    assert!(out.text.starts_with("answer: \"decline\""), "{}", out.text);
    if era == Era::Modern {
        assert!(
            out.text.contains("(state-1)"),
            "request state echoed: {}",
            out.text
        );
    }
    let answer = h.seen.elicitation.lock().unwrap().clone().unwrap();
    assert_eq!(answer["action"], "decline");
    let notices = h.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("Which branch?"), "{}", notices[0]);
}

/// Answers every form with `branch = main`, and records what it was asked.
struct Answering(std::sync::Mutex<Vec<rb_mcp::ElicitationRequest>>);

#[async_trait::async_trait]
impl rb_mcp::Elicitor for Answering {
    async fn elicit(&self, request: rb_mcp::ElicitationRequest) -> rb_mcp::ElicitationAnswer {
        self.0.lock().unwrap().push(request);
        let mut values = serde_json::Map::new();
        values.insert("branch".to_string(), json!("main"));
        rb_mcp::ElicitationAnswer::Accept(values)
    }
}

async fn elicitation_reaches_the_elicitor_and_its_answer_the_server(era: Era) {
    let elicitor = Arc::new(Answering(std::sync::Mutex::new(Vec::new())));
    let host = elicitor.clone();
    let h = Harness::start_with(era, move |o| o.elicitor = Some(host), |_| {}).await;
    let out = h.call("mcp__test__ask", json!({})).await;
    assert!(out.text.starts_with("answer: \"accept\""), "{}", out.text);
    let answer = h.seen.elicitation.lock().unwrap().clone().unwrap();
    assert_eq!(answer["content"], json!({ "branch": "main" }));
    let asked = elicitor.0.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].server, "test");
    assert_eq!(asked[0].message, "Which branch?");
    assert_eq!(asked[0].fields[0].name, "branch");
    assert!(h.notices().is_empty(), "{:?}", h.notices());
}

async fn prompts_and_resources_are_listed_and_read(era: Era) {
    let h = Harness::start(era).await;
    let info = h.info();
    assert_eq!(info.prompts.len(), 1);
    assert_eq!(info.prompts[0].name, "review");
    assert!(info.prompts[0].arguments[0].required);
    let missing = h
        .session
        .get_prompt("test", "review", Default::default())
        .await
        .unwrap_err();
    assert!(
        missing.contains("usage /test:review <file> [focus]"),
        "{missing}"
    );
    let messages = h
        .session
        .get_prompt(
            "test",
            "review",
            [("file".to_string(), "main.rs".to_string())].into(),
        )
        .await
        .unwrap();
    assert_eq!(messages.len(), 1);
    assert!(!messages[0].assistant);
    assert_eq!(messages[0].text, "Review main.rs carefully.");

    let resources = h.session.resources();
    assert_eq!(
        resources.len(),
        1,
        "ui:// resources are hidden: {resources:?}"
    );
    assert_eq!(resources[0].uri, "mem://notes");
    let body = h
        .session
        .read_resource("test", "mem://notes")
        .await
        .unwrap();
    assert_eq!(body.text, "remember the milk");
    assert_eq!(body.mime_type.as_deref(), Some("text/plain"));
}

/// The path in a `[... saved to <path> (<type>, <n> bytes)]` line.
fn saved_path(text: &str) -> std::path::PathBuf {
    let rest = &text[text.find("saved to ").expect(text) + "saved to ".len()..];
    rest[..rest.find(" (").expect(text)].into()
}

async fn binary_reads_and_prompts_keep_their_own_files(era: Era) {
    let h = Harness::start(era).await;
    let mut seen = Vec::new();
    for uri in ["img://a", "img://b", "img://a"] {
        let body = h.session.read_resource("test", uri).await.unwrap();
        assert!(body.binary, "{}", body.text);
        seen.push((saved_path(&body.text), uri));
    }
    for file in ["a.png", "b.png"] {
        let messages = h
            .session
            .get_prompt(
                "test",
                "review",
                [("file".to_string(), file.to_string())].into(),
            )
            .await
            .unwrap();
        seen.push((saved_path(&messages[1].text), file));
    }
    // Every read and fetch has its own file, and each still holds its bytes.
    let paths: std::collections::BTreeSet<_> = seen.iter().map(|(path, _)| path).collect();
    assert_eq!(paths.len(), seen.len(), "{seen:?}");
    for (path, bytes) in &seen {
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            *bytes,
            "{}",
            path.display()
        );
    }
}

async fn roots_are_the_session_directories(era: Era) {
    if era == Era::Modern {
        // A stateless server cannot ask the client a question on the
        // connection; it would use input_required, which a test elsewhere
        // covers.
        return;
    }
    let h = Harness::start(era).await;
    let out = h.call("mcp__test__roots", json!({})).await;
    assert!(!out.is_error, "{out:?}");
    let roots = h.seen.roots.lock().unwrap().clone().unwrap();
    assert_eq!(roots["roots"][0]["uri"], "file:///work/project");
    assert_eq!(roots["roots"][1]["uri"], "file:///work/shared");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disabled_server_offers_nothing_and_comes_back_when_enabled() {
    let h = Harness::start(Era::Legacy).await;
    h.session.disable("test").await.unwrap();
    assert_eq!(h.info().state, McpServerState::Disabled);
    assert!(h.tool_names().is_empty());
    let calls_before = h.seen.launches.load(Ordering::SeqCst);
    h.session.enable("test", true).await.unwrap();
    h.session.settle(Duration::from_secs(5)).await;
    assert_eq!(h.info().state, McpServerState::Ready);
    assert_eq!(h.seen.launches.load(Ordering::SeqCst), calls_before + 1);
}

#[tokio::test]
async fn a_queued_connection_does_not_launch_after_disable_and_reenable() {
    let h = Harness::start(Era::Modern).await;
    let before = h.seen.launches.load(Ordering::SeqCst);

    // On the single-thread runtime these operations complete without
    // yielding. Both attempts are queued before either is polled.
    h.session.reconnect("test").await.unwrap();
    h.session.disable("test").await.unwrap();
    assert_eq!(h.info().state, McpServerState::Disabled);
    h.session.enable("test", true).await.unwrap();
    h.session.settle(Duration::from_secs(5)).await;
    assert_eq!(h.info().state, McpServerState::Ready);
    assert_eq!(h.seen.launches.load(Ordering::SeqCst), before + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_filters_of_the_entry_apply() {
    let h = Harness::start_with(
        Era::Legacy,
        |_| {},
        |s| {
            s.include_tools = vec!["e*".into(), "steps".into()];
            s.exclude_tools = vec!["steps".into()];
        },
    )
    .await;
    assert_eq!(h.tool_names(), vec!["mcp__test__echo".to_string()]);
}
