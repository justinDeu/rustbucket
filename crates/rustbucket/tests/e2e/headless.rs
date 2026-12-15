//! `rustbucket run`: the scenarios of the headless mode.

use crate::harness::{
    Env, Holder, Reply, Script, collect, daemon_count, open_tool_uses, signal, signal_group,
};
use rb_schema::transcript::ContentBlock;
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

const OK: Option<i32> = Some(0);
const RUN_ERROR: Option<i32> = Some(1);
const USAGE: Option<i32> = Some(2);
const LIMIT: Option<i32> = Some(4);
const CANCELLED: Option<i32> = Some(130);

/// The messages of a chat request body.
fn messages(request: &Value) -> Vec<Value> {
    request["messages"].as_array().cloned().unwrap_or_default()
}

/// The text of the last message with `role` that is not a note: a session
/// opens with the runtime's skills note after the prompt.
fn last_text(request: &Value, role: &str) -> String {
    messages(request)
        .iter()
        .rev()
        .filter(|m| {
            !m["content"]
                .as_str()
                .is_some_and(|t| t.starts_with("<reminder "))
        })
        .find(|m| m["role"] == role)
        .and_then(|m| m["content"].as_str().map(str::to_string))
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_text_prints_the_final_answer() {
    let env = Env::new(Script::new().text("Hello from the fake model")).await;

    let out = env.rb(&["run", "say hi"]).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "Hello from the fake model\n");
    assert_eq!(out.stderr, "");
    let requests = env.server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["model"], "fake-1");
    assert_eq!(requests[0]["stream"], true);
    assert_eq!(last_text(&requests[0], "user"), "say hi");
    assert_eq!(messages(&requests[0])[0]["role"], "system");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_output_is_one_result_object() {
    let env = Env::new(Script::new().text("done")).await;

    let out = env.rb(&["run", "--output-format", "json", "go"]).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let result = out.json();
    assert_eq!(result["v"], rb_ipc::EVENT_VERSION);
    assert_eq!(result["type"], "result");
    assert_eq!(result["subtype"], "success");
    assert_eq!(result["is_error"], false);
    assert_eq!(result["result"], "done");
    assert_eq!(result["num_turns"], 1);
    assert_eq!(result["usage"]["input_tokens"], 11);
    assert_eq!(result["usage"]["output_tokens"], 7);
    assert_eq!(result["session_usage"]["input_tokens"], 11);
    assert_eq!(result["provider"], "fake");
    assert_eq!(result["model"], "fake-1");
    assert_eq!(result["permission_denials"], json!([]));
    let id = result["session_id"].as_str().expect("the session id");
    assert!(!id.is_empty());
    assert_eq!(result["resume"], id, "a native session resumes by its id");
    assert!(result["duration_ms"].is_u64());
    assert!(result.get("failure_kind").is_none());
    assert!(result.get("error").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_file_round_trip_feeds_the_file_back_to_the_model() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "read_file", json!({"path": "note.txt"}))
            .text("The note says: buy milk"),
    )
    .await;
    env.write_file("note.txt", "buy milk\n");

    let out = env
        .rb(&["run", "--output-format", "json", "what is in note.txt?"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let result = out.json();
    assert_eq!(result["result"], "The note says: buy milk");
    assert_eq!(result["num_turns"], 2);
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    let tool_message = messages(&requests[1])
        .into_iter()
        .find(|m| m["role"] == "tool")
        .expect("the second request carries the tool result");
    assert_eq!(tool_message["tool_call_id"], "call_1");
    assert!(
        tool_message["content"]
            .as_str()
            .is_some_and(|text| text.contains("buy milk")),
        "tool result: {tool_message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_would_ask_is_denied_and_the_model_is_told() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("I could not run it"),
    )
    .await;

    let out = env
        .rb(&["run", "--output-format", "json", "make the marker"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let result = out.json();
    assert_eq!(result["result"], "I could not run it");
    let denials = result["permission_denials"].as_array().expect("denials");
    assert_eq!(denials.len(), 1, "result: {result}");
    assert_eq!(denials[0]["tool"], "shell");
    assert_eq!(denials[0]["args"]["command"], "touch ran.marker");
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "a denied call must not run"
    );
    let requests = env.server.requests();
    let told = last_text(&requests[1], "tool");
    assert!(
        told.contains("no one is present"),
        "the model must learn why: {told}"
    );
}

/// A headless run's own prompt is admitted owner intent: the auto reviewer
/// judges the call against it with `latest_instruction_from_owner` true,
/// and a denial keeps the reviewer's sentence everywhere the user and the
/// model look — the tool result, the transcript and the audit record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_auto_reviewer_sees_the_headless_prompt_and_names_its_reason() {
    let sentence = "the owner asked to run python3 app.py, not a cargo build";
    let denied = format!("auto reviewer denied: {sentence}");
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "cargo build -q"}))
            .text(
                r#"{"decision":"deny","reason":"the owner asked to run python3 app.py, not a cargo build"}"#,
            )
            .text("I left the build alone"),
    )
    .await;
    env.append_init_lua(
        r#"rb.opt.permissions = {
  modes = { auto = { reviewer = { provider = "fake", model = "fake-1" } } },
}"#,
    );

    let out = env
        .rb(&[
            "run",
            "--output-format",
            "json",
            "--permission-mode",
            "auto",
            "--verbose",
            "run python3 app.py please",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains(&denied),
        "the run's stderr must say why: {}",
        out.stderr
    );
    let requests = env.server.requests();
    assert_eq!(requests.len(), 3, "two model turns and one review");
    // The reviewer's request: the headless prompt is the owner's intent.
    let payload: Value =
        serde_json::from_str(&last_text(&requests[1], "user")).expect("a JSON review payload");
    assert_eq!(payload["user_intent"], json!(["run python3 app.py please"]));
    assert_eq!(payload["latest_instruction_from_owner"], true);
    assert_eq!(payload["tool"], "shell");
    assert_eq!(payload["arguments"]["command"], "cargo build -q");
    // The model learns the reviewer's own sentence, not just the category.
    assert_eq!(last_text(&requests[2], "tool"), denied);
    let result = out.json();
    assert_eq!(result["result"], "I left the build alone");
    let denials = result["permission_denials"].as_array().expect("denials");
    assert_eq!(denials.len(), 1, "{result}");
    assert_eq!(denials[0]["reason"], denied);
    assert!(
        !env.work_dir.join("Cargo.lock").exists(),
        "the denied build never ran"
    );
    // The transcript's tool result and the audit entry both keep it.
    let id = result["session_id"].as_str().expect("the session id");
    let record = env.store().load(id).await.expect("the session was saved");
    let transcript_denial = record
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                output,
                is_error: true,
                tool_name: Some(name),
                ..
            } if name == "shell" => Some(output.clone()),
            _ => None,
        })
        .expect("a denied tool result in the transcript");
    assert_eq!(transcript_denial, denied);
    let audit = record
        .entries
        .iter()
        .find(|entry| entry.plugin == "rustbucket.core" && entry.kind == "auto_review")
        .expect("an auto review audit entry");
    assert_eq!(audit.data["decision"], "deny");
    assert_eq!(audit.data["reason"], "denied");
    assert_eq!(audit.data["explanation"], sentence);
    assert_eq!(audit.data["authorization"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_permission_mode_that_allows_the_call_lets_it_run() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("done"),
    )
    .await;

    let out = env.rb(&["run", "--dangerous", "make the marker"]).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(env.work_dir.join("ran.marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigint_cancels_the_turn_and_exits_130() {
    let env = Env::new(Script::new().reply(Reply::Hang)).await;
    let child = env.spawn(&["run", "--output-format", "json", "think forever"]);
    env.server.wait_for_requests(1).await;

    signal(&child, libc::SIGINT);
    let out = collect(child).await;

    assert_eq!(out.code, CANCELLED, "stderr: {}", out.stderr);
    let result = out.json();
    assert_eq!(result["subtype"], "cancelled");
    assert_eq!(result["is_error"], true);
    assert_eq!(result["error"], "interrupted");
}

/// A terminal's Ctrl-C and GNU `timeout` signal the run's whole process
/// group. The daemon the run started is shared with every other client, so
/// it must not be in that group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signal_to_the_runs_group_leaves_the_daemon_it_started_running() {
    let env = Env::new(Script::new().reply(Reply::Hang).text("second run")).await;
    let child = env.spawn_in_group(&["run", "--output-format", "json", "think forever"]);
    env.server.wait_for_requests(1).await;
    assert_eq!(daemon_count(&env), 1);

    signal_group(&child, libc::SIGINT);
    let out = collect(child).await;

    assert_eq!(out.code, CANCELLED, "stderr: {}", out.stderr);
    assert_eq!(
        daemon_count(&env),
        1,
        "the daemon outlived the group signal"
    );
    let again = env.rb(&["run", "--output-format", "json", "again"]).await;
    assert_eq!(again.code, OK, "stderr: {}", again.stderr);
    assert_eq!(again.json()["result"], "second run");
    assert_eq!(daemon_count(&env), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_cancels_the_turn_and_exits_143() {
    let env = Env::new(Script::new().reply(Reply::Hang)).await;
    let child = env.spawn(&["run", "think forever"]);
    env.server.wait_for_requests(1).await;

    signal(&child, libc::SIGTERM);
    let out = collect(child).await;

    assert_eq!(out.code, Some(143), "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "");
}

/// A run inside a sandbox gets SIGHUP when the sandbox closes. It ends the
/// way a SIGTERM does: the turn is cancelled, the session closes, the log is
/// whole and no lock is left, so a later `--resume` works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sighup_cancels_the_turn_and_leaves_a_resumable_session() {
    let env = Env::new(Script::new().reply(Reply::Hang).text("after the hang")).await;
    let child = env.spawn(&["run", "--output-format", "json", "think forever"]);
    env.server.wait_for_requests(1).await;

    signal(&child, libc::SIGHUP);
    let out = collect(child).await;

    assert_eq!(out.code, Some(143), "stderr: {}", out.stderr);
    let result = out.json();
    assert_eq!(result["subtype"], "cancelled");
    assert_eq!(result["error"], "terminated");
    let id = result["session_id"].as_str().expect("the session id");
    let record = env.store().load(id).await.expect("the session was saved");
    assert!(open_tool_uses(&record).is_empty(), "no orphan tool_use");
    // The log ends on a whole line: a torn write would lose its last record.
    let dir = env
        .store()
        .session_dir_checked(id)
        .expect("the store could look")
        .expect("a session directory");
    let log = std::fs::read(dir.join("log.jsonl")).expect("read the log");
    assert!(log.ends_with(b"\n"), "the last log line is whole");

    let again = env
        .rb(&["run", "--resume", id, "--output-format", "json", "again"])
        .await;
    assert_eq!(again.code, OK, "stderr: {}", again.stderr);
    assert_eq!(again.json()["result"], "after the hang");
}

/// `RUSTBUCKET_SESSIONS_DIR` moves the sessions tree off the data dir: the
/// socket, the pid and the logs stay under the data dir, the sessions
/// persist on the named directory. The point is the resume: a fresh, empty
/// data dir with the same sessions dir finds the session again, which is
/// how a sandbox keeps its runtime files private while sessions persist on
/// a host directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_sessions_dir_outlives_a_fresh_data_dir() {
    let mut env = Env::new(Script::new().text("first").text("resumed")).await;
    let sessions = env.root().join("kept-sessions");
    env.sessions_dir = Some(sessions.clone());

    let first = env.rb(&["run", "--output-format", "json", "one"]).await;
    assert_eq!(first.code, OK, "stderr: {}", first.stderr);
    assert_eq!(first.json()["result"], "first");
    let id = first.json()["session_id"]
        .as_str()
        .expect("the session id")
        .to_string();

    // The session lives under the moved dir, and the data dir grew no
    // sessions tree of its own.
    let record = env.store().peek(&id).await.expect("the session was saved");
    assert!(!record.messages.is_empty());
    let dir = env
        .store()
        .session_dir_checked(&id)
        .expect("the store could look")
        .expect("a session directory");
    assert!(dir.join("log.jsonl").is_file(), "{}", dir.display());
    assert!(
        dir.starts_with(&sessions),
        "the log sits under the moved dir: {}",
        dir.display()
    );
    assert!(
        !env.data_dir.join("sessions").exists(),
        "the data dir must hold no sessions"
    );

    // A fresh, empty data dir with the same sessions dir: --resume finds it.
    let fresh = env.root().join("fresh-data");
    std::fs::create_dir_all(&fresh).expect("create the fresh data dir");
    let mut resume = env.command(&["run", "--resume", &id, "--output-format", "json", "go on"]);
    resume.env("RUSTBUCKET_DATA_DIR", &fresh);
    let resumed = collect(resume.spawn().expect("spawn rustbucket")).await;
    assert_eq!(resumed.code, OK, "stderr: {}", resumed.stderr);
    assert_eq!(resumed.json()["result"], "resumed");
    assert_eq!(resumed.json()["session_id"], id);

    // The resume ran on a daemon of the fresh data dir, which `Env` does not
    // stop on drop: stop it here, so nothing outlives the roots.
    let mut kill = env.command(&["server", "kill", "--force"]);
    kill.env("RUSTBUCKET_DATA_DIR", &fresh);
    let stopped = collect(kill.spawn().expect("spawn rustbucket")).await;
    assert_eq!(stopped.code, Some(0), "server kill: {}", stopped.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_stops_the_run_and_exits_4() {
    let env = Env::new(Script::new().reply(Reply::Hang)).await;

    let out = env
        .rb(&["run", "--timeout", "1s", "--output-format", "json", "slow"])
        .await;

    assert_eq!(out.code, LIMIT, "stderr: {}", out.stderr);
    let result = out.json();
    assert_eq!(result["subtype"], "error");
    assert_eq!(result["failure_kind"], "timeout");
    assert_eq!(result["error"], "timed out after 1s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_turns_stops_a_tool_loop_and_exits_4() {
    let env = Env::new(Script::with(|n, _| {
        Reply::Tools(vec![(
            format!("call_{n}"),
            "read_file".to_string(),
            json!({"path": "note.txt"}),
        )])
    }))
    .await;
    env.write_file("note.txt", "x\n");

    let out = env
        .rb(&["run", "--max-turns", "2", "--output-format", "json", "loop"])
        .await;

    assert_eq!(out.code, LIMIT, "stderr: {}", out.stderr);
    let result = out.json();
    assert_eq!(result["subtype"], "error");
    assert_eq!(result["failure_kind"], "max_turns");
    assert_eq!(result["max_turns"], 2);
    assert_eq!(result["num_turns"], 2);
    assert_eq!(env.server.request_count(), 2, "no third request");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_error_is_a_run_error() {
    let env = Env::new(Script::new().reply(Reply::Http {
        status: 500,
        body: r#"{"error":{"message":"the fake model broke"}}"#.to_string(),
    }))
    .await;

    let out = env.rb(&["run", "hello"]).await;

    assert_eq!(out.code, RUN_ERROR);
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr.starts_with("error: ") && out.stderr.contains("the fake model broke"),
        "stderr: {}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_error_keeps_the_partial_text_in_the_result() {
    let env = Env::new(Script::new().reply(Reply::StreamError("overloaded".into()))).await;

    let out = env.rb(&["run", "--output-format", "json", "hello"]).await;

    assert_eq!(out.code, RUN_ERROR, "stderr: {}", out.stderr);
    let result = out.json();
    assert_eq!(result["subtype"], "error");
    assert_eq!(result["failure_kind"], "provider_error");
    assert_eq!(result["is_error"], true);
    assert!(result["error"].as_str().unwrap().contains("overloaded"));
    assert_eq!(result["result"], "par", "result: {result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_continues_the_saved_session() {
    let env = Env::new(Script::new().text("noted: 42").text("you said 42")).await;
    let first = env
        .rb(&["run", "--output-format", "json", "remember 42"])
        .await;
    assert_eq!(first.code, OK, "stderr: {}", first.stderr);
    let id = first.json()["session_id"].as_str().unwrap().to_string();

    let second = env
        .rb(&[
            "run",
            "--resume",
            &id,
            "--output-format",
            "json",
            "what did I say?",
        ])
        .await;

    assert_eq!(second.code, OK, "stderr: {}", second.stderr);
    let result = second.json();
    assert_eq!(result["session_id"], id.as_str());
    assert_eq!(result["result"], "you said 42");
    let requests = env.server.requests();
    let texts: Vec<String> = messages(&requests[1])
        .iter()
        .filter_map(|m| m["content"].as_str().map(str::to_string))
        .collect();
    assert!(texts.contains(&"remember 42".to_string()), "{texts:?}");
    assert!(texts.contains(&"noted: 42".to_string()), "{texts:?}");
    assert_eq!(texts.last().unwrap(), "what did I say?");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_picks_the_latest_session_of_the_directory() {
    let env = Env::new(Script::new().text("one").text("two")).await;
    let first = env
        .rb(&["run", "--output-format", "json", "first prompt"])
        .await;
    let id = first.json()["session_id"].as_str().unwrap().to_string();

    let second = env
        .rb(&[
            "run",
            "--continue",
            "--output-format",
            "json",
            "second prompt",
        ])
        .await;

    assert_eq!(second.code, OK, "stderr: {}", second.stderr);
    assert_eq!(second.json()["session_id"], id.as_str());
    let requests = env.server.requests();
    assert_eq!(last_text(&requests[1], "user"), "second prompt");
    assert!(
        messages(&requests[1])
            .iter()
            .any(|m| m["content"] == "first prompt"),
        "the first prompt is part of the second request"
    );
}

/// A session stores its canonical directory. `--continue` has to find it
/// again from a `--cwd` that spells the same directory with `..` or through
/// a symlink.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_finds_the_session_of_a_cwd_spelled_another_way() {
    let env = Env::new(Script::new().text("one").text("two").text("three")).await;
    env.write_file("proj/keep.txt", "x\n");
    std::os::unix::fs::symlink(env.work_dir.join("proj"), env.work_dir.join("link"))
        .expect("symlink");

    let first = env
        .rb(&[
            "run",
            "--cwd",
            "proj",
            "--output-format",
            "json",
            "first prompt",
        ])
        .await;
    let id = first.json()["session_id"].as_str().unwrap().to_string();

    for (n, spelled) in ["proj/../proj", "link"].into_iter().enumerate() {
        let again = env
            .rb(&[
                "run",
                "--cwd",
                spelled,
                "--continue",
                "--output-format",
                "json",
                "again",
            ])
            .await;
        assert_eq!(again.code, OK, "{spelled}: {}", again.stderr);
        assert_eq!(again.json()["session_id"], id.as_str(), "{spelled}");
        assert_eq!(env.server.request_count(), n + 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_without_a_session_is_a_run_error() {
    let env = Env::new(Script::new()).await;

    let out = env.rb(&["run", "--continue", "hello"]).await;

    assert_eq!(out.code, RUN_ERROR);
    assert!(out.stderr.contains("no saved session"), "{}", out.stderr);
}

/// A run cannot open a browser, so a provider that signs in through one and
/// has no stored sign-in, as the daemon reports in its handshake, stops the
/// run before a session opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_without_its_browser_sign_in_is_a_run_error() {
    let env = Env::new(Script::new().text("never")).await;
    env.append_init_lua(r#"rb.providers.register("openai-chatgpt")"#);

    let out = env
        .rb(&["run", "--provider", "openai-chatgpt", "hello"])
        .await;

    assert_eq!(out.code, RUN_ERROR, "{}", out.stderr);
    assert!(out.stderr.contains("not signed in"), "{}", out.stderr);
    assert_eq!(env.server.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_json_starts_with_init_and_ends_with_one_result() {
    let env = Env::new(Script::new().text("streamed answer")).await;

    let out = env
        .rb(&["run", "--output-format", "stream-json", "go"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let lines = out.lines();
    let mut previous = 0;
    for (i, line) in lines.iter().enumerate() {
        assert_eq!(line["v"], rb_ipc::EVENT_VERSION, "line {i}: {line}");
        let delta = [
            "text_delta",
            "thinking_delta",
            "tool_use_delta",
            "tool_progress",
        ]
        .contains(&line["type"].as_str().unwrap_or_default());
        assert_eq!(
            line["ts"].is_u64(),
            !delta,
            "a time unless a delta: line {i}: {line}"
        );
        let seq = line["seq"].as_u64().expect("a seq");
        assert!(seq > previous, "seq rises: line {i}: {line}");
        previous = seq;
        assert_eq!(line["session_id"], lines[0]["session_id"]);
    }
    let init = &lines[0];
    assert_eq!(init["type"], "init");
    assert_eq!(init["provider"], "fake");
    assert_eq!(init["model"], "fake-1");
    assert_eq!(init["cwd"], env.work_dir.to_string_lossy().as_ref());
    assert_eq!(init["permission_mode"], "regular");
    assert_eq!(init["resumed"], false);
    assert!(init["version"].as_str().is_some_and(|v| !v.is_empty()));
    let tools: Vec<&str> = init["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap())
        .collect();
    assert!(
        tools.contains(&"read_file") && tools.contains(&"shell"),
        "{tools:?}"
    );
    assert!(
        init["config_layers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|layer| layer.as_str().unwrap().ends_with("init.lua")),
        "{init}"
    );
    assert_eq!(
        init["plugins"],
        json!([]),
        "no spec names a plugin, and the runtime is no plugin"
    );

    let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
    assert!(types.contains(&"text_delta"), "{types:?}");
    assert_eq!(
        types.iter().filter(|t| **t == "result").count(),
        1,
        "{types:?}"
    );
    assert_eq!(types.last(), Some(&"result"), "{types:?}");
    let last = lines.last().unwrap();
    assert_eq!(last["result"], "streamed answer");
    assert_eq!(last["subtype"], "success");
    assert_eq!(last["session_id"], init["session_id"]);
    let deltas: String = lines
        .iter()
        .filter(|l| l["type"] == "text_delta")
        .map(|l| l["text"].as_str().unwrap())
        .collect();
    assert_eq!(deltas, "streamed answer");
}

/// The shape of a whole stream, with what changes between runs (ids,
/// times, paths) replaced. Set `UPDATE_SNAPSHOTS=1` to rewrite the file
/// after a change that is meant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_json_envelope_matches_the_snapshot() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "read_file", json!({"path": "note.txt"}))
            .text("The note says: buy milk"),
    )
    .await;
    env.write_file("note.txt", "buy milk\n");

    let out = env
        .rb(&[
            "run",
            "--output-format",
            "stream-json",
            "what is in note.txt?",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let snapshot: String = join_deltas(out.lines())
        .into_iter()
        .map(|mut line| {
            normalize(&mut line, &env);
            serde_json::to_string(&line).unwrap() + "\n"
        })
        .collect();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/e2e/snapshots/stream_json_read_file.ndjson");
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, &snapshot).expect("write snapshot");
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "no snapshot at {}: {err}. Run with UPDATE_SNAPSHOTS=1.",
            path.display()
        )
    });
    if expected != snapshot {
        let want: Vec<&str> = expected.lines().collect();
        let got: Vec<&str> = snapshot.lines().collect();
        for i in 0..want.len().max(got.len()) {
            if want.get(i) != got.get(i) {
                panic!(
                    "stream differs from the snapshot at line {i}\nexpected: {}\n     got: {}\n(UPDATE_SNAPSHOTS=1 rewrites it)",
                    want.get(i).unwrap_or(&"<end>"),
                    got.get(i).unwrap_or(&"<end>")
                );
            }
        }
    }
}

/// Each run of deltas of one block as one delta with the run's last `seq`:
/// the daemon joins such runs when the reader falls behind, so how many
/// lines a run takes depends on timing, and what they carry does not.
fn join_deltas(lines: Vec<Value>) -> Vec<Value> {
    let mut joined: Vec<Value> = Vec::new();
    for line in lines {
        let field = match line["type"].as_str() {
            Some("text_delta" | "thinking_delta") => "text",
            Some("tool_use_delta") => "partial_json",
            _ => {
                joined.push(line);
                continue;
            }
        };
        match joined.last_mut() {
            Some(last) if last["type"] == line["type"] && last["id"] == line["id"] => {
                let more = line[field].as_str().unwrap().to_string();
                let text = last[field].as_str().unwrap().to_string() + &more;
                last[field] = json!(text);
                last["seq"] = line["seq"].clone();
            }
            _ => joined.push(line),
        }
    }
    joined
}

/// Replace the parts of a line that differ between runs.
fn normalize(value: &mut Value, env: &Env) {
    match value {
        Value::String(text) => {
            let temp_root = env.work_dir.parent().unwrap().to_string_lossy().to_string();
            *text = text.replace(&temp_root, "<tmp>");
            if is_uuid(text) {
                *text = "<uuid>".to_string();
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| normalize(v, env)),
        Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                match key.as_str() {
                    "created_at" | "duration_ms" | "at_ms" => *v = json!(0),
                    "ts" => *v = json!("<ts>"),
                    "version" => *v = json!("<version>"),
                    // The tool list grows with every tool a feature adds.
                    "tools" => *v = json!("<tools>"),
                    // The system token count includes the working directory
                    // in the prompt, so it follows the length of the test
                    // base path. The prompt tests check what it says.
                    "system" if v.is_number() => *v = json!("<tokens>"),
                    // The prompt's hashes hold the date and the paths, and
                    // its sections the instruction files above the test's
                    // directory. `prompt_sections.rs` checks what it says.
                    "prompt" => *v = json!("<prompt>"),
                    _ => normalize(v, env),
                }
            }
        }
        _ => {}
    }
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_prompt_can_come_from_stdin() {
    let env = Env::new(Script::new().text("ok")).await;
    let mut child = env
        .command(&["run", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"prompt from a pipe\n").await.unwrap();
    drop(stdin);

    let out = collect(child).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(
        last_text(&env.server.requests()[0], "user"),
        "prompt from a pipe"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn piped_text_comes_before_the_argument_and_files_name_the_prompt() {
    let env = Env::new(Script::new().text("ok").text("ok")).await;
    env.write_file("ask.md", "the question from a file");

    // The argument alone never reads stdin, so piped context is a file.
    let mut child = env
        .command(&["run", "--file", "/dev/stdin", "review this"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"diff text").await.unwrap();
    drop(stdin);
    assert_eq!(collect(child).await.code, OK);
    let out = env.rb(&["run", "--file", "ask.md"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);

    let requests = env.server.requests();
    assert_eq!(last_text(&requests[0], "user"), "diff text\n\nreview this");
    assert_eq!(last_text(&requests[1], "user"), "the question from a file");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn append_system_prompt_reaches_the_model() {
    let env = Env::new(Script::new().text("ok")).await;

    let out = env
        .rb(&[
            "run",
            "--append-system-prompt",
            "Always answer in haiku.",
            "hi",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let system = last_text(&env.server.requests()[0], "system");
    assert!(system.contains("Always answer in haiku."), "{system}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_mistakes_exit_2_before_any_request() {
    let env = Env::new(Script::new().text("never")).await;

    // No prompt: stdin is closed and empty.
    let none = env.rb(&["run"]).await;
    assert_eq!(none.code, USAGE, "{}", none.stderr);
    assert!(none.stderr.contains("stdin has no text"), "{}", none.stderr);

    // An option clap rejects.
    let bad_flag = env.rb(&["run", "--max-turns", "0", "x"]).await;
    assert_eq!(bad_flag.code, USAGE);

    // A provider the daemon does not know.
    let provider = env.rb(&["run", "--provider", "nope", "x"]).await;
    assert_eq!(provider.code, USAGE, "{}", provider.stderr);
    assert!(
        provider.stderr.contains("unknown provider nope"),
        "{}",
        provider.stderr
    );

    // A permission mode the daemon does not know.
    let mode = env.rb(&["run", "--permission-mode", "nope", "x"]).await;
    assert_eq!(mode.code, USAGE, "{}", mode.stderr);
    assert!(
        mode.stderr.contains("unknown permission mode"),
        "{}",
        mode.stderr
    );

    // A file that is not there.
    let file = env.rb(&["run", "--file", "missing.md"]).await;
    assert_eq!(file.code, USAGE);

    assert_eq!(env.server.request_count(), 0);
    // Give a stray late request time to show up.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(env.server.request_count(), 0);
}

/// Scripts start many runs at once. They share one daemon: the first starts
/// it and the others wait for it instead of starting rivals.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_cold_starts_share_one_daemon() {
    let env = Env::new(Script::with(|_, _| Reply::Text("ok".to_string()))).await;

    let runs: Vec<_> = (0..6)
        .map(|i| env.spawn(&["run", &format!("prompt {i}")]))
        .collect();
    for run in runs {
        let out = collect(run).await;
        assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    }

    assert_eq!(env.server.request_count(), 6);
    assert_eq!(daemon_count(&env), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cwd_sets_where_the_session_works() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "read_file", json!({"path": "inner.txt"}))
            .text("read it"),
    )
    .await;
    env.write_file("sub/inner.txt", "inside\n");

    let out = env
        .rb(&[
            "run",
            "--cwd",
            "sub",
            "--output-format",
            "json",
            "read inner.txt",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let tool_result = last_text(&env.server.requests()[1], "tool");
    assert!(tool_result.contains("inside"), "{tool_result}");
    let system = last_text(&env.server.requests()[0], "system");
    assert!(
        system.contains(&format!("{}/sub", env.work_dir.display())),
        "the environment block names the cwd: {system}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_and_provider_flags_reach_the_request() {
    let env = Env::new(Script::new().text("ok").text("ok")).await;

    let model = env.rb(&["run", "--model", "other-model", "hi"]).await;
    let provider = env
        .rb(&["run", "--provider", "fake", "--output-format", "json", "hi"])
        .await;

    assert_eq!(model.code, OK, "stderr: {}", model.stderr);
    assert_eq!(provider.code, OK, "stderr: {}", provider.stderr);
    let requests = env.server.requests();
    assert_eq!(requests[0]["model"], "other-model");
    // Naming the active provider preserves its selected model.
    assert_eq!(requests[1]["model"], "fake-1");
    assert_eq!(provider.json()["model"], "fake-1");
}

#[tokio::test]
async fn a_provider_switch_never_silently_selects_the_first_model() {
    for (models, explicit, expected) in [
        ("'a', 'b'", false, Some("b")),
        ("'a', 'b'", true, Some("a")),
        ("'a'", false, None),
        ("", false, Some("b")),
    ] {
        let env = Env::new(Script::new().text("ok")).await;
        env.append_init_lua(&format!(
            r#"rb.providers.add({{ name = "second", kind = "openai-compat",
                 base_url = "{}", default_model = "b", models = {{ {models} }} }})"#,
            env.server.base_url(env.wire),
        ));
        let mut args = vec!["run", "--provider", "second"];
        if explicit {
            args.extend(["--model", "a"]);
        }
        args.push("hi");
        let out = env.rb(&args).await;
        if let Some(model) = expected {
            assert_eq!(out.code, OK, "{}", out.stderr);
            assert_eq!(env.server.requests()[0]["model"], model);
        } else {
            assert_eq!(out.code, USAGE, "{}", out.stderr);
            assert!(out.stderr.contains("--model"), "{}", out.stderr);
            assert_eq!(env.server.request_count(), 0);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verbose_names_each_tool_call_on_stderr() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "read_file", json!({"path": "note.txt"}))
            .text("done"),
    )
    .await;
    env.write_file("note.txt", "x\n");

    let out = env.rb(&["run", "-v", "look"]).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "done\n");
    assert!(
        out.stderr
            .contains(r#"tool: read_file {"path":"note.txt"}"#),
        "stderr: {}",
        out.stderr
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resuming_an_unknown_session_is_a_run_error() {
    let env = Env::new(Script::new().text("never")).await;

    let out = env.rb(&["run", "--resume", "no-such-session", "hi"]).await;

    assert_eq!(out.code, RUN_ERROR);
    assert!(out.stderr.starts_with("error: "), "{}", out.stderr);
    assert_eq!(env.server.request_count(), 0);
}

/// A consumer that stops reading (`| head -1`) ends the run instead of
/// leaving it to work on for no one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_stdout_cancels_the_run() {
    let env = Env::new(Script::with(|n, _| {
        Reply::Tools(vec![(
            format!("call_{n}"),
            "read_file".to_string(),
            json!({"path": "note.txt"}),
        )])
    }))
    .await;
    env.write_file("note.txt", "x\n");
    let mut child = env.spawn(&["run", "--output-format", "stream-json", "loop"]);
    let stdout = child.stdout.take().unwrap();
    let mut first = String::new();
    tokio::io::BufReader::new(stdout)
        .read_line(&mut first)
        .await
        .unwrap();
    assert!(first.contains(r#""type":"init""#), "{first}");
    // The reader is dropped here, closing the pipe.

    let out = collect(child).await;

    assert_eq!(out.code, CANCELLED, "stderr: {}", out.stderr);
    assert!(out.stderr.contains("stdout was closed"), "{}", out.stderr);
}

/// A parent that keeps stdin open and writes nothing, as agent tools and
/// job runners do, must not hang a run that has its prompt as an argument.
/// The run never waits on stdin: an idle pipe gets no wait and no message,
/// which the old wait ended with. Text already there stays unread, with a
/// note on stderr.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_argument_never_waits_on_stdin() {
    let env = Env::new(Script::new().text("ok").text("ok")).await;
    let mut child = env
        .command(&["run", "hello"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let held_open = child.stdin.take().unwrap();

    let out = collect(child).await;
    drop(held_open);

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "ok\n");
    assert!(
        !out.stderr.contains("stdin"),
        "nothing is said about stdin: {}",
        out.stderr
    );
    assert_eq!(last_text(&env.server.requests()[0], "user"), "hello");

    // Text already on the pipe is left unread, and the run says so instead
    // of dropping it in silence. The pipe is filled before the run starts, so
    // the count the run takes does not depend on timing.
    let (reader, mut writer) = std::io::pipe().unwrap();
    std::io::Write::write_all(&mut writer, b"ignored").unwrap();
    drop(writer);
    let child = env
        .command(&["run", "again"])
        .stdin(Stdio::from(reader))
        .spawn()
        .unwrap();
    let out = collect(child).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("ignoring 7 bytes waiting on stdin")
            && out.stderr.contains("--file /dev/stdin"),
        "the run names what it left and how to send it: {}",
        out.stderr
    );
    assert_eq!(last_text(&env.server.requests()[1], "user"), "again");
}

/// `--continue` in the directory where another client has the session open
/// is a daily mistake. The run says so and leaves that client's session as
/// it was: not closed, not switched to dangerous mode, not given run options.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_leaves_a_session_another_client_holds_alone() {
    let env = Env::new(Script::new().text("one").text("still here")).await;
    let first = env.rb(&["run", "--output-format", "json", "first"]).await;
    assert_eq!(first.code, OK, "stderr: {}", first.stderr);
    let id = first.json()["session_id"].as_str().unwrap().to_string();
    let (mut holder, held) = Holder::open(&env, Some(&id)).await;
    assert_eq!(held, id);

    for args in [
        vec![
            "run",
            "--resume",
            &id,
            "--dangerous",
            "--max-turns",
            "1",
            "hi",
        ],
        vec!["run", "--continue", "--dangerous", "hi"],
    ] {
        let out = env.rb(&args).await;
        assert_eq!(out.code, RUN_ERROR, "{args:?}: {}", out.stderr);
        assert!(
            out.stderr.contains("open in another client"),
            "{}",
            out.stderr
        );
    }

    assert_eq!(env.server.request_count(), 1, "no run reached the model");
    let events = holder.drain(Duration::from_millis(300)).await;
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert!(!names.contains(&"SessionClosed"), "{names:?}");
    assert!(!names.contains(&"PermissionModeChanged"), "{names:?}");
    assert_eq!(holder.status(&id).await, (true, true));

    // The session still works for its holder, and without run options.
    holder
        .send(json!({"SendMessage": {
            "session_id": id, "content": "again", "mentions": []
        }}))
        .await;
    holder.until("TurnReady").await;
    assert_eq!(
        last_text(&env.server.requests()[1], "user"),
        "again",
        "the holder's turn ran"
    );
}

/// A session lives while a client holds it. A TUI that quits while a tool
/// of its turn runs takes the session with it: the turn is cancelled, the
/// call answered, the session saved and closed, and a run resumes it from
/// disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tui_that_quits_mid_turn_ends_its_session_and_a_run_resumes_it() {
    let env = Env::new(
        Script::new()
            .text("one")
            .tool(
                "call_1",
                "shell",
                json!({"command": "touch started.marker; sleep 30"}),
            )
            .text("done"),
    )
    .await;
    let first = env.rb(&["run", "--output-format", "json", "first"]).await;
    let id = first.json()["session_id"].as_str().unwrap().to_string();
    let (mut tui, _) = Holder::open_with(&env, Some(&id), json!({"dangerous": true})).await;
    tui.send(json!({"SendMessage": {
        "session_id": id, "content": "think", "mentions": []
    }}))
    .await;
    rb_engine_testing::wait_for_file(&env.work_dir.join("started.marker")).await;
    drop(tui);
    let mut probe = Holder::connect(&env).await;
    // The daemon notices the disconnect on its own time.
    for _ in 0..100 {
        if probe.status(&id).await == (false, false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(probe.status(&id).await, (false, false), "it ended");

    // What the close saved, before anything resumes it: the running call
    // has its answer.
    let saved = env.store().peek(&id).await.expect("saved");
    assert!(open_tool_uses(&saved).is_empty(), "every call answered");
    assert!(
        saved
            .messages
            .iter()
            .any(|m| m.content.iter().any(|b| matches!(
                b,
                ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "call_1"
            ))),
        "the cancelled call's result is saved"
    );

    let out = env
        .rb(&["run", "--resume", &id, "--output-format", "json", "hi"])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.json()["session_id"], id.as_str());
}

/// A session its TUI left is closed and saved: `--continue` resumes it from
/// disk, and the run leaves nothing behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_continues_a_session_its_client_left() {
    let env = Env::new(Script::new().text("one").text("two")).await;
    let first = env.rb(&["run", "--output-format", "json", "first"]).await;
    let id = first.json()["session_id"].as_str().unwrap().to_string();
    let (tui, _) = Holder::open(&env, Some(&id)).await;
    drop(tui);
    let mut probe = Holder::connect(&env).await;
    for _ in 0..100 {
        if probe.status(&id).await == (false, false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(probe.status(&id).await, (false, false));

    let out = env
        .rb(&["run", "--continue", "--output-format", "json", "again"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.json()["session_id"], id.as_str());
    assert_eq!(probe.status(&id).await, (false, false));
}

/// The daemon backs the run's check: a client that is not the input owner
/// cannot change the session's mode or run options, so a run that loses the
/// race for a session changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_client_cannot_change_a_held_sessions_settings() {
    let env = Env::new(Script::new().text("one")).await;
    let first = env.rb(&["run", "--output-format", "json", "first"]).await;
    let id = first.json()["session_id"].as_str().unwrap().to_string();
    let (mut owner, _) = Holder::open(&env, Some(&id)).await;
    // A second client watches the session: resuming one another client
    // holds is refused.
    let mut other = Holder::connect(&env).await;
    other
        .send(json!({ "AttachSession": { "session_id": id } }))
        .await;
    other.until("AttachAccepted").await;

    other
        .send(json!({"SetRunOptions": {"session_id": id, "deny_asks": true}}))
        .await;
    let error = other.until("Error").await;
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("owned by another client"),
        "{error}"
    );
    other
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": "plan"}}))
        .await;
    let error = other.until("Error").await;
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("owned by another client"),
        "{error}"
    );

    other
        .send(json!({"DetachSession": {"session_id": id}}))
        .await;
    other.until("DetachAcknowledged").await;
    assert_eq!(owner.status(&id).await, (true, true));
    let events = owner.drain(Duration::from_millis(300)).await;
    assert!(
        events
            .iter()
            .all(|(name, _)| name != "SessionClosed" && name != "PermissionModeChanged"),
        "{events:?}"
    );
}

/// A run that fails during setup closes the session it opened, and the empty
/// record it leaves does not become what `--continue` picks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_setup_failure_leaves_nothing_open_and_continue_skips_it() {
    let env = Env::new(Script::new().text("one").text("two")).await;
    let first = env.rb(&["run", "--output-format", "json", "first"]).await;
    let id = first.json()["session_id"].as_str().unwrap().to_string();

    let typo = env
        .rb(&["run", "--permission-mode", "alow", "fix it"])
        .await;
    assert_eq!(typo.code, USAGE, "stderr: {}", typo.stderr);

    // `ListSessions` hides empty sessions, so read the store the way
    // `sessions ls --all` does.
    let all = env.rb(&["sessions", "ls", "--all", "--json"]).await;
    assert_eq!(all.code, OK, "stderr: {}", all.stderr);
    let all = all.json();
    let empty: Vec<&str> = all
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["message_count"] == 0)
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(empty.len(), 1, "the failed run saved an empty session");
    let mut client = Holder::connect(&env).await;
    assert_eq!(client.status(empty[0]).await, (false, false));

    let again = env
        .rb(&["run", "--continue", "--output-format", "json", "again"])
        .await;
    assert_eq!(again.code, OK, "stderr: {}", again.stderr);
    assert_eq!(again.json()["session_id"], id.as_str());
}

/// Stdout and stderr in the same closed pipe (`2>&1 | head -1`): the run
/// still ends with the cancelled code, not a panic's 101.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_stdout_and_stderr_still_exit_with_the_cancelled_code() {
    use std::io::BufRead;
    let env = Env::new(Script::with(|n, _| {
        Reply::Tools(vec![(
            format!("call_{n}"),
            "read_file".to_string(),
            json!({"path": "note.txt"}),
        )])
    }))
    .await;
    env.write_file("note.txt", "x\n");
    let (reader, writer) = std::io::pipe().expect("pipe");
    let mut command = env.command(&["run", "--output-format", "stream-json", "loop"]);
    command
        .stdout(Stdio::from(writer.try_clone().expect("clone the pipe")))
        .stderr(Stdio::from(writer));
    let child = command.spawn().expect("spawn rustbucket");
    // The command still holds the write end. Without this the pipe would
    // stay open after the run ends.
    drop(command);

    let first = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        std::io::BufReader::new(reader)
            .read_line(&mut line)
            .expect("read the first line");
        line
        // The reader is dropped here, closing the pipe.
    })
    .await
    .unwrap();
    assert!(first.contains(r#""type":"init""#), "{first}");

    let out = collect(child).await;

    assert_eq!(out.code, CANCELLED);
}

/// A run that is killed cannot close its session, and no other client holds
/// it. The daemon closes it with the run's connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_is_killed_leaves_no_session_open() {
    let env = Env::new(Script::new().reply(Reply::Hang)).await;
    let _daemon = env.serve().await;
    let child = env.spawn(&["run", "think forever"]);
    env.server.wait_for_requests(1).await;
    let all = env.rb(&["sessions", "ls", "--all", "--json"]).await;
    let id = all.json()[0]["id"]
        .as_str()
        .expect("the run's session")
        .to_string();
    let (mut holder, _) = Holder::open(&env, None).await;
    assert!(holder.status(&id).await.0, "live while the run works");

    signal(&child, libc::SIGKILL);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while holder.status(&id).await.0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the daemon kept the session of a run that is gone"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    collect(child).await;
}
