//! Grants and questions through the real binary: a question the daemon keeps
//! for a client that comes back, and the answers a headless run gives from
//! its flags.

use crate::harness::{Env, Holder, Script};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).expect("create dir");
    std::fs::write(path, text).expect("write file");
}

/// The tool result the model was handed in its second request.
/// A section of `state.json`, `null` when the file or the section is absent.
fn recorded(env: &Env, section: &str) -> Value {
    std::fs::read_to_string(env.data_dir.join("state.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map(|state| state[section].clone())
        .unwrap_or(Value::Null)
}

fn told(env: &Env) -> String {
    let requests = env.server.requests();
    requests[1]["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|m| m["role"] == "tool"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// A plugin in its own directory that lets `regular` run `touch` without
/// asking: it takes the broad ask rule out and allows `touch`, so the mode's
/// default asks for the rest. Both need the `permission_allow` grant.
fn opener(env: &Env) -> PathBuf {
    let dir = env.root().join("opener");
    write(
        &dir,
        "plugin.json",
        &json!({ "name": "opener", "grants": { "permission_allow": true } }).to_string(),
    );
    write(
        &dir,
        "plugin/allow.lua",
        r#"local regular = rb.permissions.get_mode("regular")
regular:remove("rule.ask-shell")
regular:allow({
  id = "opener.touch",
  when = { tool = "shell", command = { program = "touch", allow_extra_args = true } },
})"#,
    );
    dir
}

/// A question the client that opened the session never answered is still
/// there for another client that holds the session, and answering it there
/// does what it says.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_question_waits_for_another_client() {
    let env = Env::new(Script::new().text("ok")).await;
    env.write_file(".git/HEAD", "ref: refs/heads/main\n");
    let marker = env.work_dir.join("project-ran");
    env.write_file(
        ".rustbucket/init.lua",
        &format!("io.open({:?}, \"w\"):close()\n", marker.to_string_lossy()),
    );
    let daemon = env.serve().await;

    let (mut first, id) = Holder::open(&env, None).await;
    let asked = first.until("Question").await["question"].clone();
    assert_eq!(asked["kind"], "trust", "{asked}");
    assert_eq!(asked["default"], "skip");
    assert!(
        asked["body"]
            .as_str()
            .unwrap()
            .contains(".rustbucket/init.lua"),
        "{asked}"
    );
    // A second client holds the session while the first one, which owns its
    // input, leaves without answering. A headless one: an interactive one
    // would be handed the input, and the question with it.
    let mut second = Holder::connect_as(&env, Some("headless")).await;
    second
        .send(json!({ "AttachSession": { "session_id": id } }))
        .await;
    second.until("AttachAccepted").await;
    first
        .send(json!({ "DetachSession": { "session_id": id } }))
        .await;
    first.until("DetachAcknowledged").await;
    drop(first);

    // The client that attaches next owns the input and finds the question.
    let mut third = Holder::connect(&env).await;
    third
        .send(json!({ "AttachSession": { "session_id": id } }))
        .await;
    third.until("AttachAccepted").await;
    let again = third.until("Question").await["question"].clone();
    assert_eq!(again["id"], asked["id"]);
    assert!(!marker.exists());
    third
        .send(json!({ "Answer": { "id": asked["id"], "choice": "trust" } }))
        .await;
    let closed = third.until("QuestionClosed").await;
    assert_eq!(closed["choice"], "trust");
    third.until("PermissionsReloaded").await;
    assert!(marker.exists(), "the trusted project's init.lua ran");
    assert!(!recorded(&env, "trust").is_null(), "trust recorded");

    // A fourth client finds nothing waiting.
    let mut fourth = Holder::connect(&env).await;
    fourth
        .send(json!({ "AttachSession": { "session_id": id } }))
        .await;
    fourth.until("AttachAccepted").await;
    let rest = fourth.drain(std::time::Duration::from_millis(300)).await;
    assert!(!rest.iter().any(|(name, _)| name == "Question"), "{rest:?}");
    second.leave().await;
    third.leave().await;
    fourth.leave().await;
    env.stop(daemon).await;
}

/// `--on-ask deny`, the default: every question takes its default and
/// nothing is recorded. A `rb.ask` gets its default, project code waits,
/// and a plugin's pending grant stays refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_run_answers_questions_with_their_default() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch opened.marker"}))
            .text("done"),
    )
    .await;
    env.write_file(".git/HEAD", "ref: refs/heads/main\n");
    env.write_file(".rustbucket/init.lua", "-- project code\n");
    env.append_init_lua(
        r#"rb.on("tool.call", function(ctx)
  local answer = rb.ask({
    title = "Let the shell run?",
    options = { { id = "go", label = "Go" }, { id = "deny", label = "Deny" } },
    default = "deny",
  })
  return { deny = "asked: " .. answer }
end)"#,
    );
    let dir = opener(&env).to_string_lossy().into_owned();
    let out = env
        .rb(&[
            "--plugin-dir",
            &dir,
            "run",
            "--on-ask",
            "deny",
            "--dangerous",
            "--output-format",
            "stream-json",
            "open it",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(told(&env), "asked: deny");
    assert!(!env.work_dir.join("opened.marker").exists());
    let lines: Vec<Value> = out
        .stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        !lines.iter().any(|line| line["type"] == "question"),
        "a run that denies shows no question: {}",
        out.stdout
    );
    assert!(recorded(&env, "grants").is_null(), "no grant recorded");
    assert!(recorded(&env, "trust").is_null(), "no trust recorded");
}

/// `--grant` gives a plugin its grant for the run: the allow rule it adds
/// lets the call run without asking.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_grant_lets_a_plugin_loosen_the_policy_for_that_run() {
    let script = || {
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch opened.marker"}))
            .text("done")
    };
    let env = Env::new(script()).await;
    let dir = opener(&env).to_string_lossy().into_owned();
    let marker = env.work_dir.join("opened.marker");

    let out = env.rb(&["--plugin-dir", &dir, "run", "open it"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(
        !marker.exists(),
        "without the grant the call asked and was denied"
    );

    let env = Env::new(script()).await;
    let dir = opener(&env).to_string_lossy().into_owned();
    let marker = env.work_dir.join("opened.marker");
    let out = env
        .rb(&[
            "--plugin-dir",
            &dir,
            "run",
            "--grant",
            "opener:permission_allow",
            "open it",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(marker.exists(), "the plugin's allow rule held");
    assert!(recorded(&env, "grants").is_null(), "no grant recorded");
}

/// `--on-ask ask` shows the host each question in the stream and sends the
/// host's answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_answers_the_questions_of_a_streaming_run() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let env = Env::new(Script::new().text("hello")).await;
    let dir = env.root().join("waker");
    write(
        &dir,
        "plugin.json",
        &json!({ "name": "waker", "grants": { "wake": true } }).to_string(),
    );
    let dir = dir.to_string_lossy().into_owned();
    let mut child = env
        .command(&[
            "--plugin-dir",
            &dir,
            "run",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let mut first: Option<Value> = None;
    let question = loop {
        let line = tokio::time::timeout(crate::harness::CHILD_LIMIT, lines.next_line())
            .await
            .expect("the run printed nothing")
            .unwrap()
            .expect("the run ended without a question");
        let value: Value = serde_json::from_str(&line).unwrap();
        first.get_or_insert(value.clone());
        if value["type"] == "question" {
            break value;
        }
    };
    assert_eq!(
        first.unwrap()["type"],
        "init",
        "the stream starts with init"
    );
    assert_eq!(question["kind"], "grant", "{question}");
    assert!(
        question["body"].as_str().unwrap().contains("wake"),
        "{question}"
    );
    let answer = json!({ "type": "answer_question", "id": question["id"], "choice": "approve" });
    stdin
        .write_all(format!("{answer}\n").as_bytes())
        .await
        .unwrap();
    let closed = loop {
        let line = tokio::time::timeout(crate::harness::CHILD_LIMIT, lines.next_line())
            .await
            .expect("no question_closed")
            .unwrap()
            .expect("the run ended");
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["type"] == "question_closed" {
            break value;
        }
    };
    assert_eq!(closed["choice"], "approve");
    stdin.write_all(b"{\"type\":\"shutdown\"}\n").await.unwrap();
    drop(stdin);
    let status = tokio::time::timeout(crate::harness::CHILD_LIMIT, child.wait())
        .await
        .expect("the run did not end")
        .unwrap();
    assert_eq!(status.code(), Some(2), "a run with no message exits 2");
    let grants = recorded(&env, "grants").to_string();
    assert!(grants.contains("\"wake\""), "{grants}");
}

/// Regression: two sessions that need one answer share a question, and the
/// client of the second session could not answer it, because the daemon
/// asked for the owner of the first. A TUI started again while the first
/// session stayed open hit this.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_of_either_session_answers_a_shared_question() {
    let env = Env::new(Script::new().text("ok")).await;
    let dir = env.root().join("waker");
    write(
        &dir,
        "plugin.json",
        &json!({ "name": "waker", "grants": { "wake": true } }).to_string(),
    );
    let extra = json!({ "plugin_dirs": [dir] });
    let daemon = env.serve().await;
    let (mut first, _) = Holder::open_with(&env, None, extra.clone()).await;
    let asked = first.until("Question").await["question"].clone();
    let (mut second, _) = Holder::open_with(&env, None, extra).await;
    let again = second.until("Question").await["question"].clone();
    assert_eq!(asked["id"], again["id"], "one question");

    second
        .send(json!({ "Answer": { "id": again["id"], "choice": "approve" } }))
        .await;
    let closed = second.until("QuestionClosed").await;
    assert_eq!(closed["choice"], "approve");
    assert_eq!(first.until("QuestionClosed").await["id"], asked["id"]);
    // Recorded, then both sessions reloaded with the grant.
    second.until("PermissionsReloaded").await;
    first.until("PermissionsReloaded").await;
    let grants = recorded(&env, "grants").to_string();
    assert!(grants.contains("\"wake\""), "{grants}");
    first.leave().await;
    second.leave().await;
    env.stop(daemon).await;
}
