//! Plugin roots and workspace trust through the real binary: a `--plugin-dir`
//! plugin that vetoes a call, and project code that waits for `rustbucket trust`.

use crate::harness::{Env, Script};
use serde_json::{Value, json};
use std::path::Path;

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).expect("create dir");
    std::fs::write(path, text).expect("write file");
}

/// The tool result the model was handed in its second request.
fn told(env: &Env) -> String {
    let requests = env.server.requests();
    requests[1]["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|m| m["role"] == "tool"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// The arch 11.3 scenario: a plugin from `--plugin-dir` registers a hook,
/// in Lua, that vetoes a call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_dir_plugin_registers_a_hook_that_vetoes_a_call() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("done"),
    )
    .await;
    let dev = env.root().join("guard");
    write(
        &dev,
        "plugin.json",
        &json!({ "name": "guard", "version": "1.0.0" }).to_string(),
    );
    write(
        &dev,
        "plugin/veto.lua",
        r#"rb.on("tool.call", function(ctx)
  if ctx.tool == "shell" then
    return { deny = "guard: no shell here" }
  end
end)"#,
    );
    let dir = dev.to_string_lossy().into_owned();

    let out = env
        .rb(&[
            "--plugin-dir",
            &dir,
            "run",
            "--permission-mode",
            "allow",
            "make the marker",
        ])
        .await;

    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "the plugin's hook vetoed the call, so it never ran"
    );
    assert_eq!(told(&env), "guard: no shell here");
}

/// The stream-json `init` event of a run: the first line that has one.
fn init_event(stdout: &str) -> Value {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["type"] == "init")
        .unwrap_or_else(|| panic!("no init event in {stdout}"))
}

/// Project code waits for the user: an untrusted workspace runs none of it,
/// `rustbucket trust` lets it run, a changed file asks again, and `--trust` runs it
/// for one run without recording anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_code_runs_only_after_rb_trust_and_a_change_asks_again() {
    let env = Env::new(
        Script::new()
            .text("one")
            .text("two")
            .text("three")
            .text("four"),
    )
    .await;
    env.write_file(".git/HEAD", "ref: refs/heads/main\n");
    let marker = env.work_dir.join("project-ran");
    let init = |note: &str| {
        format!(
            "-- {note}\nio.open({:?}, \"w\"):close()\n",
            marker.to_string_lossy()
        )
    };
    env.write_file(".rustbucket/init.lua", &init("first"));
    let run = || {
        env.rb(&[
            "run",
            "--output-format",
            "stream-json",
            "--permission-mode",
            "allow",
            "hello",
        ])
    };

    // Not trusted: nothing ran, and the run says what it skipped.
    let out = run().await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(!marker.exists(), "the project's init.lua ran untrusted");
    assert_eq!(
        init_event(&out.stdout)["skipped_project_code"],
        json!([".rustbucket/init.lua"])
    );
    assert!(
        out.stderr.contains("skipped project code"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("--trust"), "{}", out.stderr);

    // `rustbucket trust` writes a file. The daemon the first run started reads it at
    // the next session, with no restart.
    let trusted = env.rb(&["trust"]).await;
    assert_eq!(trusted.code, Some(0), "{}", trusted.stderr);
    assert!(
        trusted.stdout.contains(".rustbucket/init.lua"),
        "{}",
        trusted.stdout
    );
    let out = run().await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(marker.exists(), "a trusted project's init.lua runs");
    assert!(
        init_event(&out.stdout)
            .get("skipped_project_code")
            .is_none()
    );
    let listed = env.rb(&["trust", "--list"]).await;
    assert!(listed.stdout.contains("trusted\n"), "{}", listed.stdout);

    // A changed file asks again.
    std::fs::remove_file(&marker).unwrap();
    env.write_file(".rustbucket/init.lua", &init("second"));
    let out = run().await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(!marker.exists(), "a changed file ran without asking");
    assert_eq!(
        init_event(&out.stdout)["skipped_project_code"],
        json!([".rustbucket/init.lua"])
    );
    let listed = env.rb(&["trust", "--list"]).await;
    assert!(
        listed.stdout.contains("changed since you trusted it"),
        "{}",
        listed.stdout
    );

    // The headless flag loads it for the run and writes no record.
    let out = env
        .rb(&[
            "run",
            "--trust",
            "--output-format",
            "stream-json",
            "--permission-mode",
            "allow",
            "hello",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(marker.exists(), "--trust loads the project code");
    assert!(
        init_event(&out.stdout)
            .get("skipped_project_code")
            .is_none()
    );
    let listed = env.rb(&["trust", "--list"]).await;
    assert!(
        listed.stdout.contains("changed since you trusted it"),
        "the flag recorded nothing: {}",
        listed.stdout
    );

    // Taking the trust back leaves nothing.
    let revoked = env.rb(&["trust", "--revoke"]).await;
    assert_eq!(revoked.code, Some(0), "{}", revoked.stderr);
    let listed = env.rb(&["trust", "--list"]).await;
    assert_eq!(listed.stdout, "no trusted workspaces\n");
}
