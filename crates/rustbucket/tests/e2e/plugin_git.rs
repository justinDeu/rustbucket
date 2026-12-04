//! The `git` plugin through the real binary: a session in a repository tells
//! its clients the status, a client that attaches later is sent it, `/diff`
//! runs for a headless client, and turning the plugin off removes all of it.

use crate::harness::{Env, Holder, Script};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// Run git in `dir` the way a fixture needs it: no user config, an identity
/// of its own.
fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// git ships with rustbucket and loads when the spec names it.
fn with_git(env: &Env) {
    env.append_user_init(r#"rb.plugins.setup({ spec = { "git" } })"#);
}

fn repository(env: &Env) {
    git(&env.work_dir, &["init", "-q", "-b", "main"]);
}

/// The next `status` payload of the `git` plugin, or `None` when none comes.
async fn next_status(holder: &mut Holder, wait: Duration) -> Option<Value> {
    loop {
        let (name, body) = holder.next(wait).await?;
        if name == "Plugin" && body["plugin"] == "git" && body["name"] == "status" {
            return Some(body["payload"].clone());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_reports_the_status_of_its_repository_and_a_late_client_is_sent_it() {
    let env = Env::new(Script::new()).await;
    with_git(&env);
    repository(&env);
    env.write_file("a.txt", "one\n");
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    let first = next_status(&mut holder, Duration::from_secs(10))
        .await
        .expect("the status arrives with the session");
    assert_eq!(first["repo"], true, "{first}");
    assert_eq!(first["branch"], "main");
    assert_eq!(first["untracked"], 1);
    assert_eq!(first["staged"], 0);

    // A change made outside the session shows when the client asks again.
    git(&env.work_dir, &["add", "a.txt"]);
    holder
        .send(json!({ "PluginRequest": {
            "session_id": id, "plugin": "git", "method": "refresh", "params": {}, "id": 3,
        }}))
        .await;
    let second = loop {
        let status = next_status(&mut holder, Duration::from_secs(10))
            .await
            .expect("the change arrives");
        if status["staged"] == 1 {
            break status;
        }
    };
    assert_eq!(second["untracked"], 0, "{second}");

    // A client that attaches later is sent the last status with the attach.
    let mut late = Holder::connect(&env).await;
    late.send(json!({ "AttachSession": { "session_id": id } }))
        .await;
    late.until("AttachAccepted").await;
    let seen = next_status(&mut late, Duration::from_secs(10))
        .await
        .expect("the attach carries the status");
    assert_eq!(seen, second);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_directory_that_is_no_repository_is_reported_as_none() {
    let env = Env::new(Script::new()).await;
    with_git(&env);
    let _daemon = env.serve().await;
    let (mut holder, _id) = Holder::open(&env, None).await;
    let status = next_status(&mut holder, Duration::from_secs(10))
        .await
        .expect("a status arrives");
    assert_eq!(status, json!({ "repo": false }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_run_prints_the_diff_and_refuses_what_writes_a_file() {
    let env = Env::new(Script::new()).await;
    with_git(&env);
    repository(&env);
    env.write_file("a.txt", "one\n");
    git(&env.work_dir, &["add", "a.txt"]);
    git(&env.work_dir, &["commit", "-q", "-m", "first"]);
    env.write_file("a.txt", "two\n");

    let out = env.rb(&["run", "/diff"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains(" a.txt | 2 +-"), "{}", out.stdout);
    assert!(out.stdout.contains("\n-one\n+two\n"), "{}", out.stdout);

    let out = env.rb(&["run", "/diff --staged"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("No changes."), "{}", out.stdout);

    let out = env.rb(&["run", "/diff --output=leak.txt"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(
        out.stdout
            .contains("/diff does not pass --output=leak.txt to git."),
        "{}",
        out.stdout
    );
    assert!(
        !env.work_dir.join("leak.txt").exists(),
        "no file was written"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unnamed_or_turned_off_the_plugin_sends_no_status_and_has_no_command() {
    for init in [
        "",
        r#"rb.plugins.setup({ spec = { { "git", enabled = false } } })"#,
    ] {
        let env = Env::new(Script::new()).await;
        repository(&env);
        env.append_user_init(init);
        let _daemon = env.serve().await;
        let (mut holder, _id) = Holder::open(&env, None).await;
        assert!(
            next_status(&mut holder, Duration::from_millis(1500))
                .await
                .is_none(),
            "no status without the plugin: {init:?}"
        );
        let out = env.rb(&["run", "/diff"]).await;
        assert_eq!(
            out.code,
            Some(2),
            "an unknown command is a usage error: {}",
            out.stderr
        );
    }
}
