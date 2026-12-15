//! The daemon VM through the real binary: a plugin's `service/` half hears the
//! daemon's events, the clients an event reports are the ones a person could
//! be at, an `init.lua` that reads registries loads, and `rustbucket server reload`
//! swaps the VM.
//!
//! The daemon logs what a handler tells `rb.log`, in `logs/rustbucket.log` of
//! the data directory. A scenario reads its answers there.

use crate::harness::{Env, Holder, Script};
use serde_json::json;
use std::path::Path;
use std::time::{Duration, Instant};

const OK: Option<i32> = Some(0);

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).expect("create dir");
    std::fs::write(path, text).expect("write file");
}

/// A user plugin `watcher` whose service half logs each daemon event it
/// hears, as `watcher <event> <fields>`.
fn watcher(env: &Env) {
    let dir = env.config_dir.join("plugins/watcher");
    write(
        &dir,
        "plugin.json",
        &json!({ "name": "watcher", "version": "1.0.0", "default_enabled": true }).to_string(),
    );
    write(
        &dir,
        "service/watcher.lua",
        r#"
for _, event in ipairs({ "daemon.start", "session.opened", "session.closed", "session.deleted", "turn.finished", "plugin.unload" }) do
  rb.on(event, function(ctx)
    rb.log.info("watcher " .. event, {
      session = ctx.session_id and ctx.session_id:sub(1, 8) or nil,
      clients = ctx.clients,
      origin = ctx.origin,
      stop = ctx.stop_reason,
      reason = ctx.reason,
    })
  end)
end
"#,
    );
}

fn log_of(env: &Env) -> String {
    std::fs::read_to_string(env.daemon_paths().log_path).unwrap_or_default()
}

/// The lines of the daemon log that start with `watcher <event>` after the
/// target, until `count` of them are there.
async fn heard(env: &Env, event: &str, count: usize) -> Vec<String> {
    let needle = format!("watcher {event}");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let lines: Vec<String> = log_of(env)
            .lines()
            .filter(|line| line.contains(&needle))
            .map(str::to_string)
            .collect();
        if lines.len() >= count {
            return lines;
        }
        assert!(
            Instant::now() < deadline,
            "the daemon log has {} `{needle}` line(s), not {count}:\n{}",
            lines.len(),
            log_of(env)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_handler_sees_clients_zero_for_a_headless_run() {
    let env = Env::new(Script::new().text("hello")).await;
    watcher(&env);
    let out = env.rb(&["run", "--output-format", "json", "hi"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);

    let lines = heard(&env, "turn.finished", 1).await;
    assert!(
        lines[0].contains(r#""clients":0"#) && lines[0].contains(r#""origin":"headless""#),
        "{}",
        lines[0]
    );
    assert!(lines[0].contains(r#""stop":"end_turn""#), "{}", lines[0]);
    // The session that run opened was a headless one.
    let opened = heard(&env, "session.opened", 1).await;
    assert!(
        opened[0].contains(r#""origin":"headless""#),
        "{}",
        opened[0]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_client_counts_and_a_headless_attach_does_not() {
    let env = Env::new(Script::new().text("one").text("two")).await;
    watcher(&env);
    let _daemon = env.serve().await;

    let (mut tui, id) = Holder::open_as(&env, Some("tui"), None, json!({})).await;
    tui.send(json!({"SendMessage": {"session_id": id, "content": "go"}}))
        .await;
    tui.until("TurnReady").await;
    let lines = heard(&env, "turn.finished", 1).await;
    assert!(
        lines[0].contains(r#""clients":1"#) && lines[0].contains(r#""origin":"tui""#),
        "{}",
        lines[0]
    );

    // A headless client attached to the same session adds no client.
    let mut run = Holder::connect_as(&env, Some("headless")).await;
    run.send(json!({"AttachSession": {"session_id": id}})).await;
    run.until("AttachAccepted").await;
    tui.send(json!({"ListSessions": {"directory": null}})).await;
    let list = tui.until("SessionList").await;
    let ours = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id.as_str())
        .expect("the session is listed");
    assert_eq!(ours["clients"], 1, "{list}");

    // A client that says nothing about its kind counts, as one that
    // predates the field must.
    let mut plain = Holder::connect_as(&env, None).await;
    plain
        .send(json!({"AttachSession": {"session_id": id}}))
        .await;
    plain.until("AttachAccepted").await;
    tui.send(json!({"ListSessions": {"directory": null}})).await;
    let list = tui.until("SessionList").await;
    let ours = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id.as_str())
        .unwrap();
    assert_eq!(ours["clients"], 2, "{list}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_session_through_the_daemon_fires_session_deleted() {
    let env = Env::new(Script::new().text("hello")).await;
    watcher(&env);
    let _daemon = env.serve().await;
    let out = env.rb(&["run", "--output-format", "json", "hi"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let id = out.json()["session_id"].as_str().unwrap().to_string();

    let out = env.rb(&["sessions", "rm", &id[..8]]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let lines = heard(&env, "session.deleted", 1).await;
    assert!(
        lines[0].contains(&format!(r#""session":"{}""#, &id[..8]))
            && lines[0].contains(r#""reason":"user""#),
        "{}",
        lines[0]
    );
}

/// The owner's `init.lua` reads registries as it loads. A daemon VM that
/// bound them to nothing would stop at the first read and skip the provider
/// the file registers after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_init_that_reads_registries_still_registers_its_providers() {
    let env = Env::new(Script::new()).await;
    env.append_init_lua(
        r#"
local allow = rb.permissions.get_mode("dangerous")
rb.permissions.register_mode("mine", { label = "Mine", description = "d", default = "ask", rules = allow:clone().rules })
rb.providers.register("zai-coding")
"#,
    );
    let _daemon = env.serve().await;
    let mut holder = Holder::connect(&env).await;
    holder.send(json!("ListProviders")).await;
    let list = holder.until("ProviderList").await;
    let zai = list["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "zai-coding")
        .expect("zai-coding is listed");
    assert_eq!(zai["source"], "lua", "registered by init.lua: {zai}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_reload_swaps_the_vm_and_a_broken_file_is_applied_up_to_its_error() {
    let env = Env::new(Script::new()).await;
    watcher(&env);
    let _daemon = env.serve().await;
    heard(&env, "daemon.start", 1).await;

    // A provider added to init.lua shows after the reload.
    env.append_init_lua("rb.providers.register(\"zai-coding\")");
    let out = env.rb(&["server", "reload"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(
        out.stdout.contains("reloaded the daemon scripts"),
        "{}",
        out.stdout
    );
    // The old VM heard it go, the new one that it starts.
    heard(&env, "plugin.unload", 1).await;
    heard(&env, "daemon.start", 2).await;
    let unload = heard(&env, "plugin.unload", 1).await;
    assert!(unload[0].contains(r#""reason":"reload""#), "{}", unload[0]);

    let mut holder = Holder::connect(&env).await;
    holder.send(json!("ListProviders")).await;
    let list = holder.until("ProviderList").await;
    let registered = list["providers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "zai-coding" && p["source"] == "lua");
    assert!(registered, "{list}");

    // A file that raises stops where it raised, and the reload applies what
    // ran before the error, as a start would.
    env.append_init_lua("error('a typo')");
    let out = env.rb(&["server", "reload"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(out.stderr.contains("a typo"), "stderr: {}", out.stderr);
    assert!(
        out.stdout.contains("with 1 problem"),
        "stdout: {}",
        out.stdout
    );
    holder.send(json!("ListProviders")).await;
    let list = holder.until("ProviderList").await;
    assert!(
        list["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "zai-coding" && p["source"] == "lua"),
        "the lines before the error applied: {list}"
    );
    assert_eq!(heard(&env, "plugin.unload", 2).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_status_reports_handoff_ready_without_opt_in() {
    let env = Env::new(Script::new()).await;
    // Env clears inherited variables and closes stdin: neither an opt-in nor
    // an owner terminal is needed for this nonmutating inspection.
    let daemon = env.serve().await;
    let out = env.rb(&["server", "status"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(out.stdout.starts_with("running pid="), "{}", out.stdout);
    assert!(out.stdout.contains(" version="), "{}", out.stdout);
    assert!(
        out.stdout.contains("handoff=ready generation=0"),
        "{}",
        out.stdout
    );
    env.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_status_reports_handoff_ready_after_ordinary_restart() {
    let env = Env::new(Script::new()).await;
    let daemon = env.serve().await;
    env.stop(daemon).await;

    let daemon = env.serve().await;
    let out = env.rb(&["server", "status"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(
        out.stdout.contains("handoff=ready generation=0"),
        "{}",
        out.stdout
    );
    env.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_status_reports_unavailable_when_control_cannot_be_inspected() {
    let env = Env::new(Script::new()).await;
    let daemon = env.serve().await;
    // Model an older daemon that serves ordinary IPC but has no control
    // endpoint. Merely knowing its PID/socket must not imply readiness.
    std::fs::remove_file(rb_daemon::control::socket_path(
        &env.daemon_paths().socket_path,
    ))
    .expect("remove isolated control socket");
    let out = env.rb(&["server", "status"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(out.stdout.contains(" version="), "{}", out.stdout);
    assert!(out.stdout.contains("handoff=unavailable"), "{}", out.stdout);
    assert!(out.stdout.contains("older daemon"), "{}", out.stdout);
    assert!(!out.stdout.contains("handoff=ready"), "{}", out.stdout);
    env.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_status_without_a_daemon_does_not_start_one() {
    let env = Env::new(Script::new()).await;
    let out = env.rb(&["server", "status"]).await;
    assert_eq!(
        out.code,
        Some(3),
        "not running, as systemctl says: {}",
        out.stderr
    );
    assert_eq!(out.stdout.trim(), "no daemon running");
    assert!(!env.daemon_paths().pid_path.exists());
    assert!(!env.daemon_paths().socket_path.exists());
    assert!(!env.data_dir.join("handoff").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_status_does_not_call_a_pending_transaction_ready() {
    let env = Env::new(Script::new()).await;
    let daemon = env.serve().await;
    let binary = json!({
        "path": "/unused-retained-binary", "sha256": "unused", "protocol": rb_ipc::PROTOCOL_VERSION,
        "provenance": "isolated status test", "reversible_checkpoint_format": rb_daemon::control::FORMAT,
    });
    let journal = json!({
        "version": 1, "generation": 7, "phase": "draining", "old": binary, "candidate": binary,
        "checkpoint": null, "failure": null,
    })
    .to_string();
    write(&env.data_dir, "handoff/journal.json", &journal);
    let out = env.rb(&["server", "status"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(out.stdout.contains("handoff=pending"), "{}", out.stdout);
    assert!(
        out.stdout.contains("activation-pending generation=7"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("handoff recover"), "{}", out.stdout);
    assert!(!out.stdout.contains("handoff=ready"), "{}", out.stdout);
    assert_eq!(
        std::fs::read_to_string(env.data_dir.join("handoff/journal.json")).unwrap(),
        journal
    );
    std::fs::remove_file(env.data_dir.join("handoff/journal.json")).unwrap();
    env.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_status_reports_interrupted_handoff_without_starting_a_daemon() {
    let env = Env::new(Script::new()).await;
    let binary = json!({
        "path": "/unused-retained-binary",
        "sha256": "unused",
        "protocol": rb_ipc::PROTOCOL_VERSION,
        "provenance": "isolated status test",
        "reversible_checkpoint_format": rb_daemon::control::FORMAT,
    });
    let journal = json!({
        "version": 1,
        "generation": 7,
        "phase": "starting",
        "old": binary,
        "candidate": binary,
        "checkpoint": null,
        "failure": null,
    })
    .to_string();
    write(&env.data_dir, "handoff/journal.json", &journal);
    let out = env.rb(&["server", "status"]).await;
    assert_eq!(out.code, Some(3), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("no daemon running"), "{}", out.stdout);
    assert!(
        out.stdout
            .contains("handoff=unavailable recovery-needed generation=7"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("handoff recover"), "{}", out.stdout);
    assert!(!env.daemon_paths().pid_path.exists());
    assert!(!env.daemon_paths().socket_path.exists());
    assert!(!env.data_dir.join("handoff/supervisor.lock").exists());
    assert_eq!(
        std::fs::read_to_string(env.data_dir.join("handoff/journal.json")).unwrap(),
        journal
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_reload_with_no_daemon_says_so() {
    let env = Env::new(Script::new()).await;
    let out = env.rb(&["server", "reload"]).await;
    assert_ne!(out.code, OK);
    assert!(out.stderr.contains("no daemon running"), "{}", out.stderr);
}
