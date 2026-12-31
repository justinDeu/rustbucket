//! `rustbucket run` as a program drives it: the session's event stream with
//! its `init` and `result`, the exit statuses, `--on-ask`, `--session-id`,
//! `--agent`, and the control lines of `--input-format stream-json`. The
//! scenarios of the headless mode that predate these are in `headless.rs`.

use crate::harness::{
    CHILD_LIMIT, Env, Holder, Reply, Script, Wire, collect, open_tool_uses, per_dialect, signal,
};
use serde_json::{Value, json};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

const OK: Option<i32> = Some(0);
const RUN_ERROR: Option<i32> = Some(1);
const USAGE: Option<i32> = Some(2);
const NEEDS_INPUT: Option<i32> = Some(3);
const TERMINATED: Option<i32> = Some(143);

per_dialect!(
    the_request_prefix_stays_put_across_tool_calls_and_a_mode_switch,
    a_plain_run_prints_the_answer_and_exits_zero,
    the_stream_starts_with_init_and_ends_with_one_result,
    a_call_that_would_ask_is_denied_by_default,
    a_rejected_key_exits_1_with_auth_error,
);

/// Declare provider `fake` again with `extra` Lua fields, replacing the
/// harness's entry.
fn redeclare(env: &Env, extra: &str) {
    let kind = match env.wire {
        Wire::OpenAiChat => "openai-compat",
        Wire::AnthropicMessages => "anthropic",
        Wire::OpenAiResponses => "openai-codex",
    };
    env.append_init_lua(&format!(
        r#"rb.providers.add({{
  name = "fake",
  kind = "{kind}",
  base_url = "{}",
  default_model = "fake-1",
  models = {{ "fake-1" }},
  {extra}
}})"#,
        env.server.base_url(env.wire),
    ));
}

/// `value` without the cache breakpoints Anthropic requests carry. A
/// breakpoint marks the end of what the request asks the provider to cache,
/// so it moves with the tail by design. What it marks is the prefix.
fn without_cache_marks(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => {
            map.remove("cache_control");
            map.values_mut()
                .for_each(|v| *v = without_cache_marks(v.take()));
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|v| *v = without_cache_marks(v.take())),
        _ => {}
    }
    value
}

/// The system prompt and the messages of a request body, as its dialect
/// names them.
fn system_and_items(wire: Wire, body: &Value) -> (String, Vec<Value>) {
    let body = &without_cache_marks(body.clone());
    match wire {
        Wire::OpenAiChat => {
            let all = body["messages"].as_array().cloned().unwrap_or_default();
            let system = all
                .iter()
                .filter(|m| m["role"] == "system")
                .map(|m| m["content"].to_string())
                .collect();
            let rest = all.into_iter().filter(|m| m["role"] != "system").collect();
            (system, rest)
        }
        Wire::AnthropicMessages => (
            body["system"].to_string(),
            body["messages"].as_array().cloned().unwrap_or_default(),
        ),
        Wire::OpenAiResponses => (
            body["instructions"].to_string(),
            body["input"].as_array().cloned().unwrap_or_default(),
        ),
    }
}

/// Providers cache by the prefix of the request, so a request has to begin
/// with the bytes of the one before it: the system prompt does not change,
/// the earlier messages do not change, across the calls of a turn, across
/// turns, and across a switch of the permission mode.
async fn the_request_prefix_stays_put_across_tool_calls_and_a_mode_switch(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .tool("call_1", "read_file", json!({"path": "note.txt"}))
            .text("the note says: buy milk")
            .text("understood"),
        wire,
    )
    .await;
    env.write_file("note.txt", "buy milk\n");
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "read note.txt"}}))
        .await;
    holder.until("TurnReady").await;
    holder
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": "plan"}}))
        .await;
    holder.until("PermissionModeChanged").await;
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "and now?"}}))
        .await;
    holder.until("TurnReady").await;

    let requests = env.server.requests();
    assert_eq!(requests.len(), 3);
    let parts: Vec<(String, Vec<Value>)> = requests
        .iter()
        .map(|body| system_and_items(wire, body))
        .collect();
    for (i, (system, items)) in parts.iter().enumerate().skip(1) {
        let (first_system, first_items) = &parts[0];
        assert_eq!(system, first_system, "request {i}: the system prompt moved");
        let (_, earlier) = &parts[i - 1];
        assert!(
            items.len() > earlier.len() && items[..earlier.len()] == earlier[..],
            "request {i} does not begin with request {}\n{earlier:#?}\nthen\n{items:#?}",
            i - 1
        );
        assert!(items.len() > first_items.len());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unlisted_resume_model_flag_uses_saved_provider_and_reports_effective_selection() {
    let env = Env::new(Script::new().text("resumed")).await;
    env.append_init_lua(&format!(
        "rb.providers.add({{ name = 'saved', kind = 'openai-compat', base_url = '{}', api_key_env = 'RB_FAKE_KEY', default_model = 'saved-default', models = {{ 'saved-default', 'chosen' }} }})",
        env.server.base_url(env.wire)
    ));
    let saved = rb_schema::session::SessionRecord::new(
        "saved",
        "saved-default",
        &env.work_dir.to_string_lossy(),
    );
    let id = saved.id.clone();
    env.store().save(&saved).await.unwrap();
    let out = env
        .rb(&[
            "run",
            "--resume",
            &id,
            "--model",
            "chosen",
            "--output-format",
            "stream-json",
            "hello",
        ])
        .await;
    assert_eq!(out.code, OK, "{}", out.stderr);
    let init = &out.lines()[0];
    assert_eq!(init["provider"], "saved");
    assert_eq!(init["model"], "chosen");
    let record = env.store().load(&id).await.unwrap();
    assert_eq!(record.provider_name, "saved");
    assert_eq!(record.model_name, "chosen");
    assert_eq!(env.server.request_count(), 1);
}

async fn a_plain_run_prints_the_answer_and_exits_zero(wire: Wire) {
    let env = Env::with_wire(Script::new().text("hi there"), wire).await;

    let out = env.rb(&["run", "hi"]).await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "hi there\n");
    assert_eq!(out.stderr, "");
    assert_eq!(env.server.request_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checked_answers_use_the_same_validation_in_all_output_formats() {
    let env = Env::new(
        Script::new()
            .text(" [ ] ")
            .text("[42]")
            .text("[\"item\"]")
            .text("oops"),
    )
    .await;
    env.write_file(
        "schema.json",
        r#"{"type":"array","items":{"type":"string"}}"#,
    );
    let bad = env
        .rb(&["run", "--output-schema", "missing.json", "read"])
        .await;
    assert_eq!(bad.code, USAGE);
    assert_eq!(env.server.request_count(), 0);
    for (format, code) in [
        ("text", OK),
        ("stream-json", RUN_ERROR),
        ("json", OK),
        ("text", RUN_ERROR),
    ] {
        let out = env
            .rb(&[
                "run",
                "--output-schema",
                "schema.json",
                "--output-format",
                format,
                "list issues",
            ])
            .await;
        assert_eq!(out.code, code, "{}", out.stderr);
        match (format, code) {
            ("text", OK) => assert_eq!(out.stdout, "[]\n"),
            ("text", _) => assert!(out.stdout.is_empty()),
            ("json", _) => assert_eq!(out.lines()[0]["structured_output"], json!(["item"])),
            _ => {
                let events = out.lines();
                let result = events.last().unwrap();
                assert_eq!(result["failure_kind"], "invalid_output");
                assert_eq!(result["is_error"], true);
                assert!(result.get("structured_output").is_none());
                assert_eq!(events.iter().filter(|e| e["type"] == "result").count(), 1);
            }
        }
    }
    for request in env.server.requests() {
        let text = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "user")
            .unwrap()
            .to_string();
        assert!(
            text.contains("list issues") && text.contains("items"),
            "{text}"
        );
    }
}

async fn the_stream_starts_with_init_and_ends_with_one_result(wire: Wire) {
    let env = Env::with_wire(Script::new().text("hi there"), wire).await;

    let out = env
        .rb(&["run", "--output-format", "stream-json", "hi"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let lines = out.lines();
    assert_eq!(lines[0]["type"], "init", "{}", lines[0]);
    assert_eq!(lines[0]["provider"], "fake");
    let results: Vec<&Value> = lines.iter().filter(|l| l["type"] == "result").collect();
    assert_eq!(results.len(), 1, "exactly one result");
    assert_eq!(lines.last().unwrap()["type"], "result", "and it is last");
    let result = results[0];
    assert_eq!(result["subtype"], "success");
    assert_eq!(result["result"], "hi there");
    assert_eq!(result["usage"]["input_tokens"], 11, "{result}");
    assert_eq!(result["session_id"], lines[0]["session_id"]);
    assert_eq!(result["resume"], lines[0]["session_id"]);
}

async fn a_call_that_would_ask_is_denied_by_default(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("I could not run it"),
        wire,
    )
    .await;

    let out = env
        .rb(&["run", "--output-format", "stream-json", "make the marker"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let lines = out.lines();
    let result = lines.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["subtype"], "success", "{result}");
    assert_eq!(result["result"], "I could not run it");
    let denials = result["permission_denials"].as_array().unwrap();
    assert_eq!(denials.len(), 1, "{result}");
    assert_eq!(denials[0]["tool"], "shell");
    assert_eq!(denials[0]["args"]["command"], "touch ran.marker");
    assert!(
        !lines.iter().any(|l| l["type"] == "approval_requested"),
        "nothing asked for an answer"
    );
    assert!(!env.work_dir.join("ran.marker").exists());
    let recorded = env.server.recorded();
    assert_eq!(recorded.len(), 2);
    assert!(
        recorded[1].body.to_string().contains("no one is present"),
        "the model learns why"
    );
}

/// A provider that rejects the key ends the run as an authentication
/// failure, with the exit status of a failed run, and prints nothing of the
/// key.
async fn a_rejected_key_exits_1_with_auth_error(wire: Wire) {
    let env = Env::with_wire(
        Script::with(|_, _| Reply::Http {
            status: 401,
            body: r#"{"error":{"message":"invalid x-api-key","type":"authentication_error"}}"#
                .into(),
        }),
        wire,
    )
    .await;
    // A key from the environment cannot be refreshed, so the 401 stands.
    // The Responses kind would otherwise try its sign-in's token endpoint.
    redeclare(
        &env,
        r#"api_key_env = "RB_FAKE_KEY", auth = rb.auth.env("RB_FAKE_KEY"),"#,
    );

    let out = env
        .rb(&["run", "--output-format", "stream-json", "hi"])
        .await;

    assert_eq!(out.code, RUN_ERROR, "stderr: {}", out.stderr);
    let lines = out.lines();
    let result = lines.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["subtype"], "error");
    assert_eq!(result["failure_kind"], "auth_error", "{result}");
    assert_eq!(result["is_error"], true);
    assert!(
        result["error"].as_str().unwrap().contains("401"),
        "the message names the status: {result}"
    );
    let error = lines
        .iter()
        .find(|l| l["type"] == "error")
        .expect("an error event");
    assert_eq!(error["code"], "auth_error");
    assert_eq!(
        lines.iter().filter(|l| l["type"] == "result").count(),
        1,
        "one result"
    );
    assert!(!out.stdout.contains("test-key") && !out.stderr.contains("test-key"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ask_under_on_ask_fail_exits_3_and_leaves_a_session_that_resumes() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("carrying on"),
    )
    .await;

    let out = env
        .rb(&[
            "run",
            "--on-ask",
            "fail",
            "--output-format",
            "stream-json",
            "make the marker",
        ])
        .await;

    assert_eq!(out.code, NEEDS_INPUT, "stderr: {}", out.stderr);
    let lines = out.lines();
    let result = lines.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["subtype"], "error");
    assert_eq!(result["failure_kind"], "needs_input", "{result}");
    assert_eq!(result["is_error"], true);
    let asked = result["permission_denials"].as_array().unwrap();
    assert_eq!(asked.len(), 1, "{result}");
    assert_eq!(asked[0]["tool"], "shell");
    assert_eq!(asked[0]["args"]["command"], "touch ran.marker");
    assert!(
        lines.iter().any(|l| l["type"] == "approval_requested"),
        "the stream says what asked"
    );
    assert_eq!(
        lines.iter().filter(|l| l["type"] == "result").count(),
        1,
        "one result"
    );
    assert!(out.stderr.contains("needs input"), "{}", out.stderr);
    assert!(!env.work_dir.join("ran.marker").exists());
    assert_eq!(env.server.request_count(), 1, "the turn ended at the ask");

    // The call has its result, so the session continues.
    let id = result["session_id"].as_str().unwrap();
    let record = env.store().load(id).await.expect("the session was saved");
    assert!(open_tool_uses(&record).is_empty(), "no orphan tool_use");
    let again = env
        .rb(&["run", "--resume", id, "--on-ask", "deny", "go on"])
        .await;
    assert_eq!(again.code, OK, "stderr: {}", again.stderr);
    assert_eq!(again.stdout, "carrying on\n");
    let second = env.server.requests()[1].to_string();
    assert!(second.contains("--on-ask fail"), "the model reads why");
}

/// `--on-ask fail` ends the run at the first call that asks, also when the
/// host feeds messages on stdin: what waits behind the turn does not run, and
/// the host does not have to close stdin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_ask_fail_ends_a_run_with_input_on_stdin_at_the_first_ask() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("never")
            .text("never either"),
    )
    .await;
    let mut host = Host::start(
        &env,
        &[
            "--on-ask",
            "fail",
            "--output-format",
            "stream-json",
            "make the marker",
        ],
    );
    host.send(json!({"type": "user_message", "text": "and then this"}))
        .await;

    let result = host.until_type("result").await;
    assert_eq!(result["failure_kind"], "needs_input", "{result}");
    // The run ends by itself, with stdin still open.
    let status = tokio::time::timeout(CHILD_LIMIT, host.child.wait())
        .await
        .expect("the run did not end at the ask")
        .expect("wait");
    let (_, stderr, rest) = host.finish().await;

    assert_eq!(status.code(), NEEDS_INPUT, "stderr: {stderr}");
    assert!(
        !rest.iter().any(|line| line["type"] == "result"),
        "one result: {rest:?}"
    );
    assert_eq!(
        env.server.request_count(),
        1,
        "the queued message did not run"
    );
    assert!(!env.work_dir.join("ran.marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_ask_allow_runs_the_call() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("made it"),
    )
    .await;

    let out = env
        .rb(&["run", "--on-ask", "allow", "make the marker"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "made it\n");
    assert!(env.work_dir.join("ran.marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_ask_allow_does_not_override_a_mode_that_denies() {
    let env = Env::new(
        Script::new()
            .tool(
                "call_1",
                "write_file",
                json!({"path": "x.txt", "content": "y"}),
            )
            .text("could not"),
    )
    .await;

    let out = env
        .rb(&[
            "run",
            "--on-ask",
            "allow",
            "--permission-mode",
            "plan",
            "write it",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(!env.work_dir.join("x.txt").exists(), "plan mode denies it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_id_names_the_new_session_before_the_run_starts() {
    let env = Env::new(Script::new().text("one").text("two")).await;
    let id = "0b5f3a52-7c1e-4a43-9a58-5d6a4f3b9e11";

    let out = env
        .rb(&[
            "run",
            "--session-id",
            id,
            "--output-format",
            "stream-json",
            "hello",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let lines = out.lines();
    assert_eq!(lines[0]["type"], "init");
    assert_eq!(lines[0]["session_id"], id);
    assert_eq!(lines.last().unwrap()["resume"], id);
    assert!(env.store().exists(id).await);

    // A second run under the id is refused and changes nothing.
    let again = env.rb(&["run", "--session-id", id, "hello again"]).await;
    assert_eq!(again.code, RUN_ERROR, "{}", again.stderr);
    assert!(again.stderr.contains("already exists"), "{}", again.stderr);
    assert_eq!(env.server.request_count(), 1);

    // The id is for a new session only, and has to be a UUID.
    let bad = env.rb(&["run", "--session-id", "not-a-uuid", "x"]).await;
    assert_eq!(bad.code, USAGE, "{}", bad.stderr);
    assert!(bad.stderr.contains("not a UUID"), "{}", bad.stderr);
    let resume = env
        .rb(&["run", "--session-id", id, "--resume", id, "x"])
        .await;
    assert_eq!(resume.code, USAGE, "{}", resume.stderr);

    // The session continues under its id.
    let next = env.rb(&["run", "--resume", id, "again"]).await;
    assert_eq!(next.code, OK, "stderr: {}", next.stderr);
    assert_eq!(next.stdout, "two\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_runs_the_session_as_the_definition() {
    let env = Env::new(Script::new().text("mapped")).await;

    let out = env
        .rb(&[
            "run",
            "--agent",
            "explore",
            "--output-format",
            "stream-json",
            "map it",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let lines = out.lines();
    let inits: Vec<&Value> = lines.iter().filter(|l| l["type"] == "init").collect();
    assert_eq!(inits.len(), 1, "one init, the one that is true");
    assert_eq!(lines[0]["type"], "init");
    assert_eq!(
        inits[0]["permission_mode"], "regular",
        "Explore inherits the session mode"
    );
    let request = &env.server.requests()[0];
    let system = request["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("You map the codebase"), "{system}");
    let mut tools: Vec<String> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap().to_string())
        .collect();
    tools.sort();
    assert_eq!(
        tools,
        [
            "agent_message_status",
            "agent_send",
            "glob",
            "grep",
            "job_kill",
            "job_output",
            "read_file",
            "shell",
            "use_skill",
            "wait"
        ]
    );
    assert_eq!(
        request["temperature"], 0.0,
        "the agent's own sampling applies"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_nobody_defined_is_a_usage_error() {
    let env = Env::new(Script::new().text("never")).await;

    let out = env.rb(&["run", "--agent", "wizard", "x"]).await;

    assert_eq!(out.code, USAGE, "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("unknown agent wizard"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("explore"), "it lists the known ones");
    assert_eq!(env.server.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_permission_mode_flag_is_in_the_init() {
    let env = Env::new(Script::new().text("ok")).await;

    let out = env
        .rb(&[
            "run",
            "--permission-mode",
            "plan",
            "--output-format",
            "stream-json",
            "x",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let lines = out.lines();
    assert_eq!(lines[0]["type"], "init");
    assert_eq!(lines[0]["permission_mode"], "plan");
    assert_eq!(
        lines.iter().filter(|l| l["type"] == "init").count(),
        1,
        "one init"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dangerous_starts_the_run_in_the_launch_only_mode() {
    let env = Env::new(Script::new().text("ok")).await;
    let out = env
        .rb(&["run", "--dangerous", "--output-format", "stream-json", "x"])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert_eq!(out.lines()[0]["permission_mode"], "dangerous");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_mode_refuses_the_launch_only_mode_and_names_the_flag() {
    let env = Env::new(Script::new().text("ok")).await;
    let out = env
        .rb(&["run", "--permission-mode", "dangerous", "x"])
        .await;
    assert_eq!(out.code, USAGE, "stderr: {}", out.stderr);
    assert!(out.stderr.contains("--dangerous"), "{}", out.stderr);
    assert_eq!(env.server.request_count(), 0);

    // The two flags exclude each other before anything reaches the daemon.
    let both = env
        .rb(&["run", "--dangerous", "--permission-mode", "plan", "x"])
        .await;
    assert_eq!(both.code, USAGE, "stderr: {}", both.stderr);
    assert!(
        both.stderr.contains("cannot be used with"),
        "{}",
        both.stderr
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dangerous_is_refused_inside_a_tool_of_the_daemon() {
    let env = Env::new(Script::new().text("ok")).await;
    for args in [&["run", "--dangerous", "x"][..], &["--dangerous"][..]] {
        let out = collect(
            env.command(args)
                .env(rb_daemon::control::TOOL_MARKER, &env.data_dir)
                .spawn()
                .expect("spawn rustbucket"),
        )
        .await;
        assert_ne!(out.code, OK, "{args:?}");
        assert!(
            out.stderr.contains("owner's to start"),
            "{args:?}: {}",
            out.stderr
        );
    }
    assert_eq!(env.server.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_session_needs_the_flag_again_to_run_in_dangerous() {
    let env = Env::new(Script::new().text("one").text("two").text("three")).await;
    let first = env
        .rb(&["run", "--dangerous", "--output-format", "json", "first"])
        .await;
    assert_eq!(first.code, OK, "stderr: {}", first.stderr);
    let id = first.json()["session_id"].as_str().unwrap().to_string();

    // Without the flag the saved mode is gone, and the run goes on in the
    // default mode.
    let plain = env
        .rb(&[
            "run",
            "--resume",
            &id,
            "--output-format",
            "stream-json",
            "second",
        ])
        .await;
    assert_eq!(plain.code, OK, "stderr: {}", plain.stderr);
    assert_eq!(plain.lines()[0]["permission_mode"], "regular");

    let again = env
        .rb(&[
            "run",
            "--resume",
            &id,
            "--dangerous",
            "--output-format",
            "stream-json",
            "third",
        ])
        .await;
    assert_eq!(again.code, OK, "stderr: {}", again.stderr);
    assert_eq!(again.lines()[0]["permission_mode"], "dangerous");
}

/// What a host does with `--input-format stream-json`: a child it writes
/// lines to and reads lines from.
struct Host {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
    seen: Vec<Value>,
}

impl Host {
    fn start(env: &Env, args: &[&str]) -> Self {
        let mut argv = vec!["run", "--input-format", "stream-json"];
        argv.extend_from_slice(args);
        let mut child = env
            .command(&argv)
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn rustbucket");
        let stdin = child.stdin.take();
        let lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        Self {
            child,
            stdin,
            lines,
            seen: Vec::new(),
        }
    }

    async fn send(&mut self, line: Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .expect("write a line");
        stdin.flush().await.expect("flush");
    }

    /// Read lines until one satisfies `want`, and return it.
    async fn until(&mut self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        loop {
            let line = tokio::time::timeout(CHILD_LIMIT, self.lines.next_line())
                .await
                .unwrap_or_else(|_| panic!("no {what} line came; saw {:#?}", self.seen))
                .expect("read a line")
                .unwrap_or_else(|| panic!("the stream ended before {what}; saw {:#?}", self.seen));
            let line: Value = serde_json::from_str(&line).expect("a JSON line");
            self.seen.push(line.clone());
            if want(&line) {
                return line;
            }
        }
    }

    async fn until_type(&mut self, kind: &str) -> Value {
        self.until(kind, |line| line["type"] == kind).await
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// Wait for the run to end: its status and stderr.
    async fn finish(mut self) -> (Option<i32>, String, Vec<Value>) {
        self.stdin = None;
        let mut rest = Vec::new();
        while let Ok(Some(line)) = self.lines.next_line().await {
            rest.push(serde_json::from_str(&line).expect("a JSON line"));
        }
        let out = tokio::time::timeout(CHILD_LIMIT, self.child.wait_with_output())
            .await
            .expect("the run did not end in time")
            .expect("wait");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            rest,
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_up_messages_run_as_turns_of_one_session() {
    let env = Env::new(Script::new().text("first answer").text("second answer")).await;
    let mut host = Host::start(&env, &["--output-format", "stream-json"]);

    // The init comes before any message, with the session id.
    let init = host.until_type("init").await;
    let id = init["session_id"].as_str().unwrap().to_string();
    assert_eq!(env.server.request_count(), 0, "no provider call yet");

    host.send(json!({"type": "user_message", "text": "one"}))
        .await;
    let first = host.until_type("result").await;
    assert_eq!(first["result"], "first answer");
    assert_eq!(first["session_id"], id.as_str());
    host.send(json!({"type": "user_message", "text": "two"}))
        .await;
    let second = host.until_type("result").await;
    assert_eq!(second["result"], "second answer");
    assert_eq!(second["session_id"], id.as_str());
    assert_ne!(first["turn_id"], second["turn_id"], "a result per turn");
    assert_eq!(
        second["usage"]["input_tokens"], 11,
        "a turn's usage is its own"
    );
    assert_eq!(second["session_usage"]["input_tokens"], 22);

    host.send(json!({"type": "shutdown"})).await;
    let (code, stderr, _) = host.finish().await;
    assert_eq!(code, OK, "stderr: {stderr}");
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    let texts = requests[1].to_string();
    assert!(
        texts.contains("one") && texts.contains("first answer") && texts.contains("two"),
        "the second turn has the first in its context: {texts}"
    );
    assert!(env.store().exists(&id).await);
}

/// A host that writes its message and closes stdin at once, as a shell
/// pipeline does, loses nothing: the lines wait while the run sets up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_written_before_the_run_is_ready_are_not_lost() {
    let env = Env::new(Script::new().text("one").text("two")).await;
    let mut host = Host::start(&env, &["--output-format", "stream-json"]);
    host.send(json!({"type": "user_message", "text": "first"}))
        .await;
    host.send(json!({"type": "user_message", "text": "second"}))
        .await;
    host.close_stdin();

    let first = host.until_type("result").await;
    let second = host.until_type("result").await;
    let (code, stderr, _) = host.finish().await;

    assert_eq!(code, OK, "stderr: {stderr}");
    assert_eq!(first["result"], "one");
    assert_eq!(second["result"], "two");
    assert_eq!(env.server.request_count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_sent_during_a_turn_waits_for_it() {
    let env = Env::new(Script::with(|n, _| match n {
        0 => Reply::Text("one".into()).stall(1, std::time::Duration::from_millis(300)),
        _ => Reply::Text("two".into()),
    }))
    .await;
    // The prompt argument is the first message. The second goes in while
    // the first turn is still streaming.
    let mut host = Host::start(&env, &["--output-format", "stream-json", "first"]);
    host.until_type("init").await;
    host.until_type("assistant_start").await;
    host.send(json!({"type": "user_message", "text": "second"}))
        .await;
    host.close_stdin();

    let first = host.until_type("result").await;
    assert_eq!(first["result"], "one");
    let second = host.until_type("result").await;
    assert_eq!(second["result"], "two");
    let (code, stderr, _) = host.finish().await;

    assert_eq!(code, OK, "stderr: {stderr}");
    assert_eq!(env.server.request_count(), 2);
}

/// A background job's end wakes the idle session, and the wake turn is still
/// running when the host sends its next message. The daemon refuses a message
/// while a turn runs, so the run keeps it and sends it again once the wake is
/// over. The wake's own result is the host's to read, and it does not answer
/// the message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wake_turn_does_not_swallow_the_next_message() {
    let env = Env::new(Script::with(|n, _| match n {
        0 => Reply::Tools(vec![(
            "call_job".into(),
            "shell".into(),
            json!({"command": "sleep 2; echo done", "run_in_background": true}),
        )]),
        1 => Reply::Text("job started".into()),
        // The wake turn, slower than the run's patience with a refusal.
        2 => Reply::After(
            std::time::Duration::from_secs(3),
            Box::new(Reply::Text("noted".into())),
        ),
        _ => Reply::Text("answered the follow-up".into()),
    }))
    .await;
    let mut host = Host::start(
        &env,
        &[
            "--dangerous",
            "--output-format",
            "stream-json",
            "start a job",
        ],
    );

    let first = host.until_type("result").await;
    assert_eq!(first["result"], "job started");
    // The job ends, and the wake turn is waiting on the model.
    env.server.wait_for_requests(3).await;
    host.send(json!({"type": "user_message", "text": "follow up please"}))
        .await;
    let answer = host
        .until("the answer to the follow-up", |line| {
            line["type"] == "result" && line["result"] == "answered the follow-up"
        })
        .await;
    host.send(json!({"type": "shutdown"})).await;
    let mut seen = host.seen.clone();
    let (code, stderr, rest) = host.finish().await;
    seen.extend(rest);

    assert_eq!(code, OK, "stderr: {stderr}");
    assert_eq!(answer["subtype"], "success", "{answer}");
    let results: Vec<&Value> = seen.iter().filter(|l| l["type"] == "result").collect();
    let texts: Vec<&str> = results
        .iter()
        .map(|l| l["result"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        texts,
        ["job started", "noted", "answered the follow-up"],
        "one result per turn, the wake's too"
    );
    let turns: std::collections::HashSet<String> =
        results.iter().map(|l| l["turn_id"].to_string()).collect();
    assert_eq!(turns.len(), 3, "three turns");
    assert_eq!(env.server.request_count(), 4, "the message ran once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_answers_an_approval_on_stdin() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("made it"),
    )
    .await;
    let mut host = Host::start(&env, &["--output-format", "stream-json", "make the marker"]);

    let asked = host.until_type("approval_requested").await;
    let item = &asked["requests"][0];
    assert_eq!(item["tool_name"], "shell");
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "a held call waits for the answer"
    );
    host.send(json!({
        "type": "answer",
        "approval_id": item["approval_id"],
        "approved": true,
    }))
    .await;
    let result = host.until_type("result").await;
    assert_eq!(result["subtype"], "success", "{result}");
    assert_eq!(result["result"], "made it");
    host.send(json!({"type": "shutdown"})).await;
    let (code, stderr, _) = host.finish().await;

    assert_eq!(code, OK, "stderr: {stderr}");
    assert!(env.work_dir.join("ran.marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_answer_ends_the_turn_with_the_reason() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("never"),
    )
    .await;
    let mut host = Host::start(&env, &["--output-format", "stream-json", "make the marker"]);

    host.until_type("approval_requested").await;
    host.send(json!({"type": "answer", "approved": false, "reason": "not that one"}))
        .await;
    let result = host.until_type("result").await;
    assert_eq!(result["subtype"], "cancelled", "{result}");
    host.send(json!({"type": "shutdown"})).await;
    let (_, stderr, _) = host.finish().await;

    assert!(!env.work_dir.join("ran.marker").exists(), "{stderr}");
    assert_eq!(env.server.request_count(), 1);
    let record_id = result["session_id"].as_str().unwrap();
    let record = env.store().load(record_id).await.unwrap();
    assert!(
        serde_json::to_string(&record.messages)
            .unwrap()
            .contains("not that one"),
        "the model reads the host's reason on resume"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_cancels_the_turn_and_the_run_goes_on() {
    let env = Env::new(Script::new().reply(Reply::Hang).text("back again")).await;
    let mut host = Host::start(&env, &["--output-format", "stream-json", "think forever"]);

    host.until_type("init").await;
    env.server.wait_for_requests(1).await;
    host.send(json!({"type": "interrupt"})).await;
    let cancelled = host.until_type("result").await;
    assert_eq!(cancelled["subtype"], "cancelled", "{cancelled}");
    host.send(json!({"type": "user_message", "text": "try again"}))
        .await;
    let next = host.until_type("result").await;
    assert_eq!(next["subtype"], "success", "{next}");
    assert_eq!(next["result"], "back again");
    host.send(json!({"type": "shutdown"})).await;
    let (code, stderr, _) = host.finish().await;

    // The last turn succeeded, so the run did.
    assert_eq!(code, OK, "stderr: {stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_while_an_approval_waits_denies_it() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("never"),
    )
    .await;
    let mut host = Host::start(&env, &["--output-format", "stream-json", "make the marker"]);

    host.until_type("approval_requested").await;
    host.send(json!({"type": "interrupt"})).await;
    let result = host.until_type("result").await;
    host.close_stdin();
    let (_, stderr, _) = host.finish().await;

    assert_eq!(result["subtype"], "cancelled", "{result}");
    assert!(!env.work_dir.join("ran.marker").exists(), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_stdin_with_no_message_is_a_usage_error() {
    let env = Env::new(Script::new().text("never")).await;
    let mut host = Host::start(&env, &["--output-format", "stream-json"]);
    host.until_type("init").await;
    host.close_stdin();

    let (code, stderr, rest) = host.finish().await;

    assert_eq!(code, USAGE, "stderr: {stderr}");
    assert!(stderr.contains("no prompt"), "{stderr}");
    let result = rest.last().expect("a result says why");
    assert_eq!(result["type"], "result");
    assert_eq!(result["failure_kind"], "config_error");
    assert_eq!(env.server.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_on_stdin_needs_the_stream_output() {
    let env = Env::new(Script::new().text("never")).await;

    let out = env.rb(&["run", "--input-format", "stream-json", "x"]).await;
    assert_eq!(out.code, USAGE, "{}", out.stderr);
    assert!(
        out.stderr.contains("--output-format stream-json"),
        "{}",
        out.stderr
    );

    let dash = env
        .rb(&[
            "run",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "-",
        ])
        .await;
    assert_eq!(dash.code, USAGE, "{}", dash.stderr);

    let ask = env.rb(&["run", "--on-ask", "ask", "x"]).await;
    assert_eq!(ask.code, USAGE, "{}", ask.stderr);
    assert_eq!(env.server.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signal_between_turns_ends_the_run_with_a_cancelled_result() {
    let env = Env::new(Script::new().text("answer")).await;
    let mut host = Host::start(&env, &["--output-format", "stream-json", "go"]);
    host.until_type("result").await;

    signal(&host.child, libc::SIGTERM);
    let cancelled = host.until_type("result").await;
    let (code, stderr, _) = host.finish().await;

    assert_eq!(code, TERMINATED, "stderr: {stderr}");
    assert_eq!(cancelled["subtype"], "cancelled", "{cancelled}");
    assert_eq!(cancelled["error"], "terminated");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sigterm_mid_turn_leaves_a_session_with_every_call_answered() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "sleep 30"}))
            .text("never"),
    )
    .await;
    let child = env.spawn(&[
        "run",
        "--dangerous",
        "--output-format",
        "stream-json",
        "sleep a while",
    ]);
    env.server.wait_for_requests(1).await;
    // Let the tool start.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;

    signal(&child, libc::SIGTERM);
    let out = collect(child).await;

    assert_eq!(out.code, TERMINATED, "stderr: {}", out.stderr);
    let lines = out.lines();
    let result = lines.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["subtype"], "cancelled");
    let id = result["session_id"].as_str().unwrap();
    let record = env.store().load(id).await.expect("the session was saved");
    assert!(open_tool_uses(&record).is_empty(), "no orphan tool_use");
}

/// A run killed outright (a CI job's SIGKILL, which no handler sees) still
/// leaves its session as its last client: the daemon ends the session, and
/// the turn in it is cancelled with it. A run that resumed a saved session
/// ends that one the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_run_ends_its_session_and_the_turn_in_it() {
    for resume in [false, true] {
        let mut script = Script::new();
        if resume {
            script = script.text("first");
        }
        let env = Env::new(
            script
                .tool(
                    "call_1",
                    "shell",
                    json!({"command": "touch started.marker; sleep 30"}),
                )
                .text("never"),
        )
        .await;
        // The daemon's own handlers say when the turn and the session end.
        let marks = env.work_dir.join("marks");
        env.append_user_init(&format!(
            r#"
rb.on("turn.finished", function(ctx)
  rb.fs.write({marks:?} .. "/finished-" .. ctx.session_id, ctx.stop_reason, {{ mkdir = true }})
end)
rb.on("session.closed", function(ctx)
  rb.fs.write({marks:?} .. "/closed-" .. ctx.session_id, "closed", {{ mkdir = true }})
end)
"#,
            marks = marks.display().to_string()
        ));
        let mut args = vec!["run", "--dangerous", "--output-format", "stream-json"];
        let saved;
        if resume {
            let first = env
                .rb(&["run", "--output-format", "stream-json", "hello"])
                .await;
            assert_eq!(first.code, OK, "stderr: {}", first.stderr);
            saved = first.lines().last().unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string();
            // That run's own turn and close are not the ones looked for.
            // Its handlers may still be writing when `run` exits, so the
            // marks go only once both are there.
            rb_engine_testing::wait_for_file(&marks.join(format!("closed-{saved}"))).await;
            rb_engine_testing::wait_for_file(&marks.join(format!("finished-{saved}"))).await;
            std::fs::remove_dir_all(&marks).expect("clear the marks");
            args.extend(["--resume", saved.as_str()]);
        }
        args.push("sleep a while");
        let child = env.spawn(&args);
        rb_engine_testing::wait_for_file(&env.work_dir.join("started.marker")).await;

        signal(&child, libc::SIGKILL);
        let out = collect(child).await;
        let id = out.lines()[0]["session_id"]
            .as_str()
            .expect("the init names the session")
            .to_string();
        rb_engine_testing::wait_for_file(&marks.join(format!("closed-{id}"))).await;
        rb_engine_testing::wait_for_file(&marks.join(format!("finished-{id}"))).await;
        let stop = std::fs::read_to_string(marks.join(format!("finished-{id}"))).unwrap();
        assert_eq!(stop, "cancelled", "resume={resume}");
        let record = env.store().load(&id).await.expect("the session was saved");
        assert!(open_tool_uses(&record).is_empty(), "no orphan tool_use");
    }
}

/// Another client detaches the run from its session while it waits for its
/// next message: the run is over, and its result says who did it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_another_client_detaches_ends_with_an_error_naming_who() {
    let env = Env::new(Script::new().text("one")).await;
    let mut host = Host::start(&env, &["--output-format", "stream-json", "first"]);
    let first = host.until_type("result").await;
    assert_eq!(first["result"], "one");

    let listed = env.rb(&["ps", "--json"]).await;
    assert_eq!(listed.code, OK, "stderr: {}", listed.stderr);
    let sessions = listed.json();
    let session = &sessions[0];
    let run = session["clients"]
        .as_array()
        .and_then(|clients| clients.iter().find(|c| c["kind"] == "headless"))
        .expect("the run is a client of its session");
    let out = env
        .rb(&[
            "detach",
            session["id"].as_str().unwrap(),
            "--client",
            &run["id"].as_u64().unwrap().to_string(),
        ])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);

    let result = host
        .until("the run's end", |line| {
            line["type"] == "result" && line["subtype"] == "error"
        })
        .await;
    let message = result["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("detached from session") && message.contains("rustbucket-cli"),
        "{result}"
    );
    let (code, _stderr, _) = host.finish().await;
    assert_eq!(code, RUN_ERROR);
    // The daemon the run started closes the session the run made once its
    // connection is gone. Stopping the daemon waits for that to be written.
    let out = env.rb(&["server", "kill", "--force"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
}
