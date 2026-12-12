//! Git through the real binary. The daemon reads the repository of every
//! session without a plugin: a session in a repository tells its clients the
//! status, and a client that attaches later is sent it. The `git` plugin adds
//! `/diff`, which runs for a headless client, and turning it off removes that.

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

/// The next repository state the daemon sends in a status, or `None` when no
/// status with one arrives in `wait`.
async fn next_git(holder: &mut Holder, wait: Duration) -> Option<Value> {
    loop {
        let (name, body) = holder.next(wait).await?;
        if name == "StatusChanged"
            && let git @ Value::Object(_) = &body["status"]["git"]
        {
            return Some(git.clone());
        }
    }
}

/// The next such state that `wanted` accepts.
async fn next_git_where(
    holder: &mut Holder,
    wait: Duration,
    wanted: impl Fn(&Value) -> bool,
    what: &str,
) -> Value {
    loop {
        let git = next_git(holder, wait)
            .await
            .unwrap_or_else(|| panic!("{what}: no repository state arrived in {wait:?}"));
        if wanted(&git) {
            return git;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_reports_the_status_of_its_repository_and_a_late_client_is_sent_it() {
    let env = Env::new(Script::new()).await;
    repository(&env);
    env.write_file("a.txt", "one\n");
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    let first = next_git_where(
        &mut holder,
        Duration::from_secs(10),
        |_| true,
        "the status arrives with the session",
    )
    .await;
    assert_eq!(
        first["head"],
        json!({ "kind": "unborn", "name": "main" }),
        "{first}"
    );
    assert_eq!(first["changes"]["untracked"], 1, "{first}");
    assert_eq!(first["changes"]["staged"], 0, "{first}");

    // A change made outside the session shows when the client asks again.
    git(&env.work_dir, &["add", "a.txt"]);
    holder
        .send(json!({ "RefreshGitStatus": { "session_id": id } }))
        .await;
    let second = next_git_where(
        &mut holder,
        Duration::from_secs(10),
        |git| git["changes"]["staged"] == 1,
        "the change arrives",
    )
    .await;
    assert_eq!(second["changes"]["untracked"], 0, "{second}");

    // A client that attaches later is sent the last status with the attach.
    let mut late = Holder::connect(&env).await;
    late.send(json!({ "AttachSession": { "session_id": id } }))
        .await;
    late.until("AttachAccepted").await;
    let seen = next_git(&mut late, Duration::from_secs(10))
        .await
        .expect("the attach carries the status");
    assert_eq!(seen, second);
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
async fn unnamed_or_turned_off_the_plugin_has_no_diff_command_and_the_status_stays() {
    for init in [
        "",
        r#"rb.plugins.setup({ spec = { { "git", enabled = false } } })"#,
    ] {
        let env = Env::new(Script::new()).await;
        repository(&env);
        env.append_user_init(init);
        let _daemon = env.serve().await;
        let (mut holder, _id) = Holder::open(&env, None).await;
        // The status is the daemon's, not the plugin's.
        next_git_where(
            &mut holder,
            Duration::from_secs(10),
            |_| true,
            &format!("the status arrives without the plugin: {init:?}"),
        )
        .await;
        let out = env.rb(&["run", "/diff"]).await;
        assert_eq!(
            out.code,
            Some(2),
            "an unknown command is a usage error: {}",
            out.stderr
        );
    }
}
