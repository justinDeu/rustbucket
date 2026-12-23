//! A harness's verbs against its real engine. These build the host with no
//! namespace, under a test directory: the namespace has tests of its own,
//! which run the binary (`tests/it`).

use super::*;
use rb_testing::TestDir;

async fn host(dir: &TestDir, mode: Option<&str>) -> Host {
    Host::start(&Options {
        root: dir.to_path_buf(),
        size: (100, 30),
        theme: None,
        mode: mode.map(str::to_string),
        checkout: Some("/work/one".into()),
    })
    .await
    .unwrap()
}

fn request(words: &[&str]) -> Request {
    Request::of(words)
}

/// Run `words`, which must succeed, and return what it printed.
async fn ok(host: &mut Host, words: &[&str]) -> String {
    let reply = host.handle(&request(words)).await;
    assert!(reply.ok, "{words:?}: {reply:?}");
    reply.output
}

async fn screen(host: &mut Host) -> String {
    ok(host, &["screen"]).await
}

fn ask_input() -> String {
    json!({ "questions": [
        { "header": "Storage", "type": "select",
          "question": "Where should the session index live, given that some users keep thousands \
                       of sessions across many workspaces?",
          "options": [
            { "label": "SQLite in the data dir", "recommended": true,
              "description": "One file, queried in place." },
            { "label": "JSON lines", "description": "Append only." },
          ] },
        { "header": "Name", "type": "text", "question": "What should the migration be called?" },
    ]})
    .to_string()
}

#[tokio::test]
async fn a_session_opens_on_the_engine_over_the_socket_pair() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    let state: Value = serde_json::from_str(&ok(&mut h, &["state"]).await).unwrap();
    assert_eq!(state["permission_mode"], "regular");
    assert_eq!(state["session"].as_str(), Some(h.session.as_str()));
    assert!(screen(&mut h).await.contains("fake"));
    assert!(dir.join("project").is_dir() && dir.join("config/init.lua").is_file());
}

#[tokio::test]
async fn partial_replies_share_one_request_until_the_last_packet() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    ok(&mut h, &["prompt", "Count to three."]).await;
    let taken = h.script.taken();
    for text in ["one, ", "two, "] {
        ok(&mut h, &["say", "--partial", text]).await;
        assert!(h.script.waiting());
        assert!(screen(&mut h).await.contains(text.trim()));
    }
    ok(&mut h, &["say", "three."]).await;
    assert!(!h.turn_running());
    assert_eq!(h.script.taken(), taken);
    assert!(screen(&mut h).await.contains("one, two, three."));
}

#[tokio::test]
async fn ask_makes_the_engines_card_and_the_answer_reaches_the_tool() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    assert_eq!(ok(&mut h, &["prompt", "Move", "the", "index."]).await, "");
    assert_eq!(ok(&mut h, &["ask", &ask_input()]).await, "");
    let card = ok(&mut h, &["screen", "--region", "question"]).await;
    assert!(
        card.contains("SQLite in the data dir") && card.contains("Storage · Name"),
        "{card}"
    );
    let long_answer = "a_migration_name_long_enough_to_run_past_the_edge_of_the_answer_box";
    ok(&mut h, &["key", "down", "enter"]).await;
    ok(&mut h, &["type", long_answer]).await;
    ok(&mut h, &["key", "enter"]).await;
    // The engine's ask tool took the answer; the model waits for more.
    assert!(h.script.waiting());
    let shown = screen(&mut h).await;
    assert!(
        shown.contains("Q  Where should the session index live"),
        "{shown}"
    );
    assert!(shown.contains("A  JSON lines"), "{shown}");
    assert!(!shown.contains("\"answer\":"), "{shown}");
    assert!(shown.contains(long_answer), "{shown}");
    ok(&mut h, &["say", "Going", "with", "JSON", "lines."]).await;
    assert!(screen(&mut h).await.contains("Going with JSON lines."));
    assert!(!h.turn_running());
}

#[tokio::test]
async fn approve_makes_the_gates_card_for_an_edit_and_the_edit_runs() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    ok(
        &mut h,
        &["file", "src/a.rs", "fn main() {\n    old();\n}\n"],
    )
    .await;
    ok(&mut h, &["prompt", "Rename", "the", "call."]).await;
    let edit = json!({ "path": "src/a.rs", "old_string": "old();", "new_string": "new();" });
    ok(&mut h, &["approve", "edit_file", &edit.to_string()]).await;
    let card = screen(&mut h).await;
    assert!(
        card.contains("edit src/a.rs +1 -1") && card.contains("new();"),
        "{card}"
    );
    ok(&mut h, &["key", "y"]).await;
    let written = std::fs::read_to_string(dir.join("project/src/a.rs")).unwrap();
    assert_eq!(written, "fn main() {\n    new();\n}\n");
}

#[tokio::test]
async fn an_auto_review_that_defers_hands_the_call_to_the_user() {
    let dir = TestDir::new();
    let mut h = host(&dir, Some("auto")).await;
    ok(&mut h, &["prompt", "Clean", "up."]).await;
    ok(
        &mut h,
        &["review", "defer", "it", "deletes", "a", "directory"],
    )
    .await;
    ok(
        &mut h,
        &["approve", "shell", r#"{"command":"rm -rf build"}"#],
    )
    .await;
    let card = screen(&mut h).await;
    assert!(
        card.contains("rm -rf build")
            && card
                .lines()
                .any(|line| line.contains("Auto review") && line.contains("deferred"))
            && card.contains("it deletes a directory"),
        "{card}"
    );
}

/// A scripted 429 fails the request and the retry layer waits it out: the
/// verb returns while the engine waits on the clock, and what is said
/// next comes through once the retry goes.
#[tokio::test]
async fn a_scripted_429_is_retried_and_then_the_model_goes_on() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    ok(&mut h, &["prompt", "Summarize."]).await;
    ok(
        &mut h,
        &["retry", "429", "--times", "1", "--retry-after", "1"],
    )
    .await;
    assert!(
        screen(&mut h)
            .await
            .contains("Rate limited (429) · Retry attempt 1/3 · Trying again")
    );
    ok(&mut h, &["wait"]).await;
    ok(&mut h, &["say", "Through."]).await;
    assert!(screen(&mut h).await.contains("Through."));
    assert!(!h.turn_running());
}

/// A turn stopped while the model streams leaves the script to the next
/// turn: what is said after the stop is the new turn's.
#[tokio::test]
async fn a_stopped_turn_leaves_what_comes_next_to_the_next_turn() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    ok(&mut h, &["prompt", "Think", "it", "over."]).await;
    ok(
        &mut h,
        &["think", "--stream", "Weighing", "the", "options."],
    )
    .await;
    assert!(h.script.starved());
    ok(&mut h, &["key", "esc"]).await;
    assert!(!h.turn_running(), "the stop ended the turn");
    assert!(!h.script.waiting(), "the stopped request waits no more");
    ok(&mut h, &["say", "Fresh", "start."]).await;
    assert!(screen(&mut h).await.contains("Fresh start."));
    assert!(!h.turn_running());
    assert_eq!(h.script.pending(), 0);
}

#[tokio::test]
async fn a_tool_call_runs_and_then_the_model_goes_on() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    ok(&mut h, &["file", "notes.md", "# Notes\n"]).await;
    ok(
        &mut h,
        &[
            "tool",
            "--then",
            "Read it.",
            "read_file",
            r#"{"path":"notes.md"}"#,
            "--prompt",
            "Read the notes.",
        ],
    )
    .await;
    let shown = screen(&mut h).await;
    assert!(
        shown.contains("Read the notes.") && shown.contains("Read it."),
        "{shown}"
    );
    assert!(!h.turn_running());
}

#[tokio::test]
async fn actions_print_nothing_and_a_failing_verb_says_why() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    for words in [
        &["type", "draft"][..],
        &["key", "left"],
        &["resize", "80x24"],
        &["theme", "github-light"],
        &["wait", "10"],
        &["review", "allow", "fine"],
    ] {
        assert_eq!(ok(&mut h, words).await, "", "{words:?}");
    }
    let cases: &[(&[&str], &str)] = &[
        (&[], "name a verb"),
        (&["fly"], "no verb \"fly\": one of prompt"),
        (&["key", "sideways"], "no key is called \"sideways\""),
        (&["retry", "200"], "not an HTTP status"),
        (&["retry", "429", "--retry-after", "-1"], "nonnegative"),
        (
            &["review", "fail", "429", "--retry-after", "NaN"],
            "nonnegative",
        ),
        (&["review", "maybe", "x"], "not allow, deny, defer or fail"),
        (&["ask", "not json"], "the input must be JSON"),
        (&["ask", "{}"], "the ask tool's input"),
        (&["ask", "@q.json"], "no file q.json"),
        (&["file", "../out", "x"], "inside the workspace"),
        (&["snapshot", "a.gif"], "a .svg or a .png"),
        (&["stop", "now"], "more words than the verb takes"),
    ];
    for (words, want) in cases {
        let reply = h.handle(&request(words)).await;
        let error = reply.error.unwrap_or_default();
        assert!(error.contains(want), "{words:?}: {error}");
    }
    assert!(screen(&mut h).await.contains("draft"));
}

/// The start's own toast is up at first; `wait --toasts` runs until it
/// leaves, on the real clock.
#[tokio::test]
async fn wait_toasts_waits_out_the_start_toast() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    ok(&mut h, &["wait"]).await;
    assert!(
        h.ui.toasts_up().unwrap(),
        "the start shows the daemon's toast"
    );
    // test-lint: allow(instant-now): the toast leaves on the real clock, which the wait runs on
    let started = Instant::now();
    ok(&mut h, &["wait", "--toasts"]).await;
    assert!(!h.ui.toasts_up().unwrap());
    assert!(
        !screen(&mut h)
            .await
            .contains("provider: harness | model: fake")
    );
    assert!(started.elapsed() > Duration::from_millis(500), "it waited");
    let reply = h.handle(&request(&["wait", "--toasts", "10"])).await;
    assert!(reply.error.unwrap().contains("takes no milliseconds"));
}

/// A verb that named no harness carries its checkout: the harness of
/// another checkout refuses it, and a named one passes.
#[tokio::test]
async fn a_verb_from_another_checkout_is_refused() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    let from = |checkout: &str| Request {
        checkout: Some(checkout.into()),
        ..request(&["type", "x"])
    };
    let reply = h.handle(&from("/work/two")).await;
    let error = reply.error.unwrap();
    assert!(
        error.contains("started from /work/one, not from /work/two"),
        "{error}"
    );
    assert!(!screen(&mut h).await.contains("❯ x"), "nothing was typed");
    assert!(h.handle(&from("/work/one")).await.ok);
    assert!(h.handle(&request(&["type", "y"])).await.ok);
}

/// `review fail` fails the reviewer's requests: auto mode cannot review
/// and hands the call to the user.
#[tokio::test]
async fn a_failing_reviewer_hands_the_call_to_the_user() {
    let dir = TestDir::new();
    let mut h = host(&dir, Some("auto")).await;
    ok(&mut h, &["prompt", "Clean", "up."]).await;
    ok(
        &mut h,
        &[
            "review",
            "fail",
            "503",
            "--times",
            "20",
            "--retry-after",
            "0",
        ],
    )
    .await;
    ok(
        &mut h,
        &["approve", "shell", r#"{"command":"rm -rf build"}"#],
    )
    .await;
    let card = screen(&mut h).await;
    assert!(
        card.contains("rm -rf build")
            && card
                .lines()
                .any(|line| line.contains("Auto review") && line.contains("unavailable"))
            && card.contains("3 attempts failed: HTTP 503, HTTP 503, HTTP 503"),
        "{card}"
    );
}

#[tokio::test]
async fn a_snapshot_comes_back_for_the_caller_to_write() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    let reply = h.handle(&request(&["snapshot", "shot.svg"])).await;
    assert!(reply.ok && reply.output.is_empty(), "{reply:?}");
    assert_eq!(reply.writes.len(), 1);
    assert_eq!(reply.writes[0].path, "shot.svg");
    use base64::Engine as _;
    let svg = base64::engine::general_purpose::STANDARD
        .decode(&reply.writes[0].base64)
        .unwrap();
    assert!(svg.starts_with(b"<svg "));
}

// ---------------------------------------------------------------------------
// Over the socket
// ---------------------------------------------------------------------------

#[tokio::test]
async fn two_named_harnesses_keep_apart_over_their_sockets() {
    use crate::socket::{bind, call, socket_path};
    let dir = TestDir::new();
    let (root_a, root_b) = (dir.join("a"), dir.join("b"));
    let start = |root: PathBuf| async move {
        Host::start(&Options {
            root,
            size: (60, 12),
            theme: None,
            mode: None,
            checkout: None,
        })
        .await
        .unwrap()
    };
    let (mut a, mut b) = (start(root_a).await, start(root_b).await);
    let (path_a, path_b) = (
        socket_path(&dir, "a").unwrap(),
        socket_path(&dir, "b").unwrap(),
    );
    let (listen_a, listen_b) = (bind(&path_a).await.unwrap(), bind(&path_b).await.unwrap());
    let idle = Duration::from_secs(600);
    let calls = async {
        let typed = call(&path_a, &request(&["type", "only", "in", "a"]))
            .await
            .unwrap();
        assert_eq!((typed.ok, typed.output.as_str()), (true, ""));
        let in_a = call(&path_a, &request(&["screen"])).await.unwrap().output;
        let in_b = call(&path_b, &request(&["screen"])).await.unwrap().output;
        assert!(in_a.contains("only in a") && !in_b.contains("only in a"));
        assert!(call(&path_a, &request(&["stop"])).await.unwrap().stopped);
        assert!(call(&path_b, &request(&["stop"])).await.unwrap().stopped);
    };
    let (served_a, served_b, ()) = tokio::join!(
        crate::cli::serve(&mut a, &listen_a, idle),
        crate::cli::serve(&mut b, &listen_b, idle),
        calls
    );
    served_a.unwrap();
    served_b.unwrap();
}

#[tokio::test]
async fn enabling_suggestions_loads_the_ui_and_tab_edits_the_draft_in_place() {
    let dir = TestDir::new();
    let mut h = host(&dir, None).await;
    ok(&mut h, &["cmd", "/plugins"]).await;
    let row = screen(&mut h)
        .await
        .lines()
        .filter(|line| line.contains("Off  "))
        .position(|line| line.contains("Off  suggestions"))
        .expect("suggestions in the fresh plugin list");
    for _ in 0..row {
        ok(&mut h, &["key", "down"]).await;
    }
    ok(&mut h, &["key", "enter", "enter"]).await;
    let list = screen(&mut h).await;
    assert!(list.contains("On   suggestions"), "{list}");
    assert!(
        !list.contains("System plugins") && !list.contains("update-ui"),
        "{list}"
    );
    assert!(list.contains("Offer a next message"), "{list}");
    ok(&mut h, &["key", "esc"]).await;
    ok(&mut h, &["say", "One test failed."]).await;
    // The harness provider's canned reply to small requests.
    let shown = screen(&mut h).await;
    assert!(shown.contains("Tab  Harness session"), "{shown}");
    ok(&mut h, &["key", "tab"]).await;
    let edited = screen(&mut h).await;
    assert!(
        edited.contains("❯ Harness session") && !edited.contains("Tab  Harness"),
        "{edited}"
    );
    assert!(!h.turn_running());
}
