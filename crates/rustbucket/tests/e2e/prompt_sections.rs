//! System prompt sections through the real binary: a plugin's section in
//! the request and in a headless run's `init` event, and `rustbucket run --child`.

use crate::harness::{Env, Script, Wire};
use serde_json::{Value, json};
use std::path::Path;

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).expect("create dir");
    std::fs::write(path, text).expect("write file");
}

/// The text of each system block of a Messages request.
fn system(body: &Value) -> Vec<String> {
    body["system"]
        .as_array()
        .expect("system blocks")
        .iter()
        .map(|block| block["text"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// The `prompt` of the run's last `init` event.
fn init_prompt(lines: &[Value]) -> Value {
    lines
        .iter()
        .rev()
        .find(|line| line["type"] == "init")
        .expect("an init event")["prompt"]
        .clone()
}

fn section_ids(prompt: &Value) -> Vec<String> {
    prompt["sections"]
        .as_array()
        .expect("sections")
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect()
}

/// A plugin's section reaches the request wrapped with the plugin's name,
/// and the run's `init` names it with its owner and hash, so a program can
/// tell when a plugin changed the prompt between runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_section_reaches_the_request_and_the_init_event() {
    let env = Env::with_wire(Script::new().text("ok"), Wire::AnthropicMessages).await;
    let dir = env.root().join("git");
    write(
        &dir,
        "plugin.json",
        &json!({ "name": "git", "prompt": { "sections": ["git.rules"] } }).to_string(),
    );
    write(
        &dir,
        "prompts/rules.md",
        "---\nid: git.rules\n---\nCommit with care.\n",
    );
    let dir = dir.to_string_lossy().into_owned();

    let out = env
        .rb(&[
            "--plugin-dir",
            &dir,
            "run",
            "--output-format",
            "stream-json",
            "hi",
        ])
        .await;

    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let blocks = system(&env.server.requests()[0]);
    assert!(
        blocks.iter().any(|text| text.ends_with(
            "<plugin-section plugin=\"git\" id=\"git.rules\">\nCommit with care.\n</plugin-section>"
        )),
        "{blocks:?}"
    );
    let prompt = init_prompt(&out.lines());
    let rules = prompt["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "git.rules")
        .expect("git.rules in init");
    assert_eq!(rules["owner"], "plugin:git");
    assert_eq!(rules["sha256"].as_str().unwrap().len(), 64);
    assert!(
        prompt["bands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["band"] == "context")
    );
}

/// `--child` gives the run the prompt a spawned agent gets: the agent's own
/// prompt, the subagent contract, what notes are. `--agent` alone puts the
/// agent's prompt in the base prompt's place and adds no contract.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_run_gets_the_child_prompt() {
    let env = Env::with_wire(Script::new().text("ok").text("ok"), Wire::AnthropicMessages).await;

    let out = env
        .rb(&[
            "run",
            "--agent",
            "explore",
            "--child",
            "--output-format",
            "stream-json",
            "map it",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let role = &system(&env.server.requests()[0])[0];
    assert!(
        role.contains("\n\nYou are running as a subagent."),
        "{role}"
    );
    assert!(role.contains("\n\nText in `<reminder"));
    assert!(!role.contains("a coding agent. You work in the user's directory"));
    let ids = section_ids(&init_prompt(&out.lines()));
    assert_eq!(ids[..3], ["core.agent", "core.subagent", "core.reminders"]);

    let out = env.rb(&["run", "--agent", "explore", "map it"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let role = &system(&env.server.requests()[1])[0];
    assert!(!role.contains("You are running as a subagent."), "{role}");
    assert!(role.contains("\n\nText in `<reminder"));

    // A child's prompt is an agent's.
    let out = env.rb(&["run", "--child", "map it"]).await;
    assert_ne!(out.code, Some(0));
    assert!(out.stderr.contains("--agent"), "{}", out.stderr);
}

/// `rustbucket prompt show` prints the report a new session in the directory gets,
/// with no turn and no provider request, and leaves no session behind.
/// `--agent` reports a child's shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_show_reports_without_a_turn_and_leaves_no_session() {
    let env = Env::with_wire(Script::new(), Wire::AnthropicMessages).await;
    let dir = env.root().join("git");
    write(
        &dir,
        "plugin.json",
        &json!({ "name": "git", "prompt": { "sections": ["git.rules"] } }).to_string(),
    );
    write(
        &dir,
        "prompts/rules.md",
        "---\nid: git.rules\n---\nCommit with care.\n",
    );
    let dir = dir.to_string_lossy().into_owned();

    let out = env
        .rb(&["--plugin-dir", &dir, "prompt", "show", "--json"])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let report = out.json();
    let rules = report["sections"]
        .as_array()
        .expect("sections")
        .iter()
        .find(|s| s["id"] == "git.rules")
        .unwrap_or_else(|| panic!("no git.rules in {report}"));
    assert_eq!(rules["owner"]["plugin"], "git");
    assert_eq!(rules["band"], "context");
    assert_eq!(report["shape"], "top_level");

    let out = env.rb(&["prompt", "show", "--agent", "explore"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(
        out.stdout.starts_with("agent explore\nsection"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("\ncore.subagent "), "{}", out.stdout);
    assert!(
        out.stdout.contains("tokens (an estimate)"),
        "{}",
        out.stdout
    );

    assert!(
        env.server.requests().is_empty(),
        "no request reached the provider"
    );
    assert!(
        env.store().list().await.expect("list").is_empty(),
        "no session was kept"
    );
}
