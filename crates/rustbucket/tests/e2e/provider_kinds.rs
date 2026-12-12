//! The three provider dialects through `base_url`: the real binary against
//! the fake server, once per dialect. Each scenario is written once and runs
//! against the chat-completions kind, the Anthropic kind and the Responses
//! kind, so a driver that ignored its `base_url` or parsed its dialect wrong
//! fails here. The wire faults and the credential scenarios run the same way.
//! Cancel, approval, restart and observer scenarios run per dialect in their
//! own files.

use crate::harness::{
    CHILD_LIMIT, Env, FAKE_ACCESS_TOKEN, FAKE_ACCOUNT, Reply, Script, collect, per_dialect,
};
use rb_testing::wire::{RecordedRequest, Wire};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

const OK: Option<i32> = Some(0);
const RUN_ERROR: Option<i32> = Some(1);

per_dialect!(
    plain_text,
    tool_round_trip,
    crlf,
    stream_error_keeps_partial_text,
    rate_limit_is_retried,
    a_stall_shorter_than_the_idle_timeout_is_waited_out,
    a_stall_past_the_idle_timeout_is_a_run_error,
    a_connection_dropped_mid_stream_is_a_run_error,
    helper_command_key_is_refreshed_after_a_401,
    entry_headers_reach_the_request,
);

fn kind_of(wire: Wire) -> &'static str {
    match wire {
        Wire::OpenAiChat => "openai-compat",
        Wire::AnthropicMessages => "anthropic",
        Wire::OpenAiResponses => "openai-codex",
    }
}

/// Declare provider `fake` again with `extra` Lua fields, replacing the
/// harness's entry.
fn redeclare(env: &Env, extra: &str) {
    env.append_init_lua(&format!(
        r#"rb.providers.add({{
  name = "fake",
  kind = "{}",
  base_url = "{}",
  default_model = "fake-1",
  models = {{ "fake-1" }},
  {extra}
}})"#,
        kind_of(env.wire),
        env.server.base_url(env.wire),
    ));
}

/// What a request carries as its credential: the key or token, without the
/// scheme.
fn credential(request: &RecordedRequest) -> Option<String> {
    match request.wire {
        Wire::AnthropicMessages => request.header("x-api-key").map(str::to_string),
        _ => request
            .header("authorization")
            .map(|value| value.trim_start_matches("Bearer ").to_string()),
    }
}

fn body_text(request: &RecordedRequest) -> String {
    request.body.to_string()
}

/// Exercise the actual CLI, socket and daemon log formatters with markers
/// that must reach their recipients without landing in diagnostic output.
#[tokio::test]
async fn diagnostics_identify_operations_without_logging_their_payloads() {
    for filter in [None, Some("rustbucket=trace,rb=trace")] {
        let env = Env::new(
            Script::new()
                .tool("call_1", "read_file", json!({"path": "note.txt"}))
                .text("answer-marker-4632"),
        )
        .await;
        env.write_file("note.txt", "tool-marker-2721");
        let mut command = env.command(&["run", "prompt-marker-7852"]);
        if let Some(filter) = filter {
            command.env("RUST_LOG", filter);
        }
        let out = collect(command.spawn().unwrap()).await;
        assert_eq!(out.code, OK, "{}", out.stderr);
        assert!(out.stdout.contains("answer-marker-4632"));
        let requests = env.server.recorded();
        assert!(body_text(&requests[0]).contains("prompt-marker-7852"));
        assert!(body_text(&requests[1]).contains("tool-marker-2721"));
        let path = env.daemon_paths().log_path;
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.contains("rustbucket starting"));
        assert!(log.contains("parsed request"));
        assert!(log.contains("SendMessage"));
        for marker in [
            "prompt-marker-7852",
            "answer-marker-4632",
            "tool-marker-2721",
        ] {
            assert!(
                !log.contains(marker),
                "{marker} leaked with filter {filter:?}"
            );
        }
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
}

/// The catalog declares the key and model. Only replace the host so the
/// real CLI and daemon exercise a complete, local tool exchange.
#[tokio::test]
async fn chat_presets_use_their_own_keys_and_defaults_through_tool_round_trips() {
    for (name, model, key) in [
        ("openai-platform", "gpt-5.4-mini", "fixture-platform"),
        ("synthetic", "hf:zai-org/GLM-4.7-Flash", "fixture-synthetic"),
    ] {
        let env = Env::new(
            Script::new()
                .tool("read_1", "read_file", json!({"path": "note.txt"}))
                .text("done"),
        )
        .await;
        env.write_file("note.txt", "fixture-tool-result");
        env.append_init_lua(&format!(
            r#"rb.providers.register("{name}", {{ base_url = "{}" }})"#,
            env.server.base_url(env.wire),
        ));
        let mut command = env.command(&["run", "--provider", name, "read note.txt"]);
        command
            .env("OPENAI_API_KEY", "fixture-platform")
            .env("SYNTHETIC_API_KEY", "fixture-synthetic");
        let out = collect(command.spawn().unwrap()).await;
        assert_eq!(out.code, OK, "{name}: {}", out.stderr);
        assert_eq!(out.stdout, "done\n");
        let recorded = env.server.recorded();
        assert_eq!(recorded.len(), 2);
        for call in &recorded {
            assert_eq!(credential(call).as_deref(), Some(key));
            assert_eq!(call.body["model"], model);
            assert_eq!(call.body["stream"], true);
        }
        assert!(body_text(&recorded[1]).contains("fixture-tool-result"));
    }
}

async fn plain_text(wire: Wire) {
    let env = Env::with_wire(Script::new().text("Hello from the fake model"), wire).await;

    let out = env.rb(&["run", "--output-format", "json", "say hi"]).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let result = out.json();
    assert_eq!(result["result"], "Hello from the fake model");
    assert_eq!(result["usage"]["input_tokens"], 11, "{result}");
    assert_eq!(result["usage"]["output_tokens"], 7, "{result}");
    let recorded = env.server.recorded();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].wire, wire,
        "the request reached the dialect's endpoint"
    );
    assert_eq!(recorded[0].body["model"], "fake-1");
    assert_eq!(recorded[0].body["stream"], true);
    assert!(body_text(&recorded[0]).contains("say hi"));

    // The credential travels the way the vendor documents.
    match wire {
        Wire::OpenAiChat => assert_eq!(credential(&recorded[0]).as_deref(), Some("test-key")),
        Wire::AnthropicMessages => {
            assert_eq!(credential(&recorded[0]).as_deref(), Some("test-key"));
            assert!(recorded[0].header("anthropic-version").is_some());
        }
        Wire::OpenAiResponses => {
            assert_eq!(credential(&recorded[0]).as_deref(), Some(FAKE_ACCESS_TOKEN));
            assert_eq!(recorded[0].header("chatgpt-account-id"), Some(FAKE_ACCOUNT));
        }
    }
}

async fn tool_round_trip(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .tool("call_1", "read_file", json!({"path": "note.txt"}))
            .text("The note says: buy milk"),
        wire,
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
    let recorded = env.server.recorded();
    assert_eq!(recorded.len(), 2);
    let second = body_text(&recorded[1]);
    assert!(
        second.contains("call_1"),
        "the call id comes back: {second}"
    );
    assert!(
        second.contains("buy milk"),
        "the tool result comes back: {second}"
    );
}

async fn crlf(wire: Wire) {
    let env = Env::with_wire(
        Script::new().reply(Reply::Text("carriage returns".into()).crlf()),
        wire,
    )
    .await;

    let out = env.rb(&["run", "say it"]).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "carriage returns\n");
}

async fn stream_error_keeps_partial_text(wire: Wire) {
    let env = Env::with_wire(
        Script::new().reply(Reply::StreamError("overloaded".into())),
        wire,
    )
    .await;

    let out = env.rb(&["run", "--output-format", "json", "hello"]).await;

    assert_eq!(out.code, RUN_ERROR, "stderr: {}", out.stderr);
    let result = out.json();
    assert_eq!(result["subtype"], "error");
    assert!(
        result["error"].as_str().unwrap().contains("overloaded"),
        "{result}"
    );
    assert_eq!(result["result"], "par", "result: {result}");
}

async fn rate_limit_is_retried(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .reply(
                Reply::Http {
                    status: 429,
                    body: r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#.into(),
                }
                .header("retry-after", "1"),
            )
            .text("after the wait"),
        wire,
    )
    .await;

    let started = Instant::now();
    let out = collect(
        env.command(&["run", "say it"])
            .env("RUSTBUCKET_MAX_RETRIES", "1")
            .spawn()
            .expect("spawn rustbucket"),
    )
    .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "after the wait\n");
    assert_eq!(env.server.request_count(), 2);
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "the retry waits the second the server asked for"
    );
}

async fn a_stall_shorter_than_the_idle_timeout_is_waited_out(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .reply(Reply::Text("slow but whole".into()).stall(2, Duration::from_millis(1500))),
        wire,
    )
    .await;

    let out = collect(
        env.command(&["run", "say it"])
            .env("RUSTBUCKET_STREAM_IDLE_TIMEOUT_SECS", "5")
            .spawn()
            .expect("spawn rustbucket"),
    )
    .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "slow but whole\n");
}

async fn a_stall_past_the_idle_timeout_is_a_run_error(wire: Wire) {
    let env = Env::with_wire(
        Script::new().reply(Reply::Text("never finished".into()).stall(2, Duration::from_secs(30))),
        wire,
    )
    .await;

    let out = collect(
        env.command(&["run", "say it"])
            .env("RUSTBUCKET_STREAM_IDLE_TIMEOUT_SECS", "1")
            .spawn()
            .expect("spawn rustbucket"),
    )
    .await;

    assert_eq!(out.code, RUN_ERROR, "stdout: {}", out.stdout);
    assert_eq!(env.server.request_count(), 1, "no retry with retries off");
}

async fn a_connection_dropped_mid_stream_is_a_run_error(wire: Wire) {
    // The first events arrive, then the server hangs up before the dialect's
    // closing event.
    let env = Env::with_wire(
        Script::new().reply(Reply::Text("cut short here".into()).drop_after(2)),
        wire,
    )
    .await;

    let out = env.rb(&["run", "say it"]).await;

    assert_eq!(out.code, RUN_ERROR, "stdout: {}", out.stdout);
    assert_eq!(env.server.request_count(), 1);
}

/// A helper command that prints `key-N` on its Nth run, and the file that
/// counts the runs.
fn helper_command(env: &Env) -> (String, std::path::PathBuf) {
    let dir = env.work_dir.parent().expect("temp root").to_path_buf();
    let runs = dir.join("helper-runs");
    let script = dir.join("helper.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho run >> {runs}\necho key-$(wc -l < {runs})\n",
            runs = runs.display()
        ),
    )
    .expect("write the helper");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script.display().to_string(), runs)
}

async fn helper_command_key_is_refreshed_after_a_401(wire: Wire) {
    let env = Env::with_wire(
        Script::with(|index, _| {
            if index == 0 {
                Reply::Http {
                    status: 401,
                    body: r#"{"error":{"message":"bad key","type":"authentication_error"}}"#.into(),
                }
            } else {
                Reply::Text("let in".into())
            }
        }),
        wire,
    )
    .await;
    let (script, runs) = helper_command(&env);
    redeclare(
        &env,
        &format!(r#"auth = rb.auth.command{{ argv = {{ "{script}" }} }},"#),
    );

    let out = env.rb(&["run", "say it"]).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "let in\n");
    let recorded = env.server.recorded();
    assert_eq!(recorded.len(), 2, "the 401 is answered by one more request");
    assert_eq!(credential(&recorded[0]).as_deref(), Some("key-1"));
    assert_eq!(credential(&recorded[1]).as_deref(), Some("key-2"));
    let runs = std::fs::read_to_string(runs).unwrap().lines().count();
    assert_eq!(
        runs, 2,
        "the helper ran once, and once more for the refresh"
    );
    // Neither the helper's keys nor its path are in anything the run printed.
    assert!(!out.stderr.contains("key-1") && !out.stderr.contains("key-2"));
}

async fn entry_headers_reach_the_request(wire: Wire) {
    let env = Env::with_wire(Script::new().text("ok"), wire).await;
    redeclare(
        &env,
        r#"api_key_env = "RB_FAKE_KEY",
  auth = rb.auth.env("RB_FAKE_KEY"),
  headers = { ["x-tenant"] = "acme" },"#,
    );

    let out = env.rb(&["run", "say it"]).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let recorded = env.server.recorded();
    assert_eq!(recorded[0].header("x-tenant"), Some("acme"));
    assert_eq!(credential(&recorded[0]).as_deref(), Some("test-key"));
}

/// A gateway that attaches the credential itself gets a request with none:
/// no empty header and no placeholder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_entry_with_no_auth_sends_no_credential() {
    for wire in [Wire::OpenAiChat, Wire::AnthropicMessages] {
        let env = Env::with_wire(Script::new().text("ok"), wire).await;
        redeclare(&env, "");

        let out = env.rb(&["run", "say it"]).await;

        assert_eq!(out.code, OK, "{wire:?} stderr: {}", out.stderr);
        let recorded = env.server.recorded();
        assert_eq!(recorded[0].header("authorization"), None, "{wire:?}");
        assert_eq!(recorded[0].header("x-api-key"), None, "{wire:?}");
    }
}

/// A key missing from the environment keeps the provider from being built,
/// so no request leaves and the run fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_key_sends_nothing() {
    let env = Env::new(Script::new().text("never")).await;

    let out = collect(
        env.command(&["run", "say it"])
            .env_remove("RB_FAKE_KEY")
            .spawn()
            .expect("spawn rustbucket"),
    )
    .await;

    assert_ne!(out.code, OK, "stdout: {}", out.stdout);
    assert_eq!(env.server.request_count(), 0);
}

/// The Responses kind lists its models at its own `base_url` too, and keeps
/// what the backend says about them for the next start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_responses_model_list_comes_from_the_base_url() {
    let env = Env::with_wire(Script::new().text("ok"), Wire::OpenAiResponses).await;

    let out = env.rb(&["run", "say it"]).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    // The daemon asks for the list after the session opened, so the run
    // can end before the cache is written.
    let path = env.cache_dir.join("codex_models.json");
    let deadline = Instant::now() + CHILD_LIMIT;
    let cache = loop {
        let cache = std::fs::read_to_string(&path).unwrap_or_default();
        if cache.contains("100000") || Instant::now() >= deadline {
            break cache;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        cache.contains("fake-1") && cache.contains("100000"),
        "{cache}"
    );
}
