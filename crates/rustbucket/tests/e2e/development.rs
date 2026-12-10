//! Durable workflows through a real, isolated daemon, without model requests.

use crate::harness::{CHILD_LIMIT, Env, Holder, Script};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

fn request(env: &Env, operation: &str, script: &str) -> Value {
    env.write_file("input", "source");
    json!({
        "operation_id": operation, "workflow": "fixture",
        "source": {
            "worktree": env.work_dir, "branch": "fixture", "revision": "fixture-full-revision",
            "inputs": {"input": "41cf6794ba4200b839c53531555f0f3998df4cbb01a4d5cb0b94e3ca5e23947d"}
        },
        "stages": [{
            "name": "test", "program": "/bin/sh", "args": ["-c", script],
            "env": {"FIXTURE": env.work_dir}, "timeout_secs": 60,
            "artifacts": ["output"]
        }]
    })
}

async fn mode(holder: &mut Holder, id: &str, mode: &str) {
    holder
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": mode}}))
        .await;
    holder.until("PermissionModeChanged").await;
}

async fn response(holder: &mut Holder) -> Value {
    tokio::time::timeout(CHILD_LIMIT, async {
        loop {
            let (name, body) = holder.next(CHILD_LIMIT).await.expect("development reply");
            match name.as_str() {
                "DevelopmentStatus" => return body["status"].clone(),
                "Error" => panic!("development request failed: {body}"),
                _ => {}
            }
        }
    })
    .await
    .expect("development reply timed out")
}

async fn submit(holder: &mut Holder, id: &str, request: &Value) -> Value {
    holder
        .send(json!({"DevelopmentSubmit": {"session_id": id, "request": request}}))
        .await;
    response(holder).await
}

async fn status(holder: &mut Holder, id: &str, operation: &str) -> Value {
    holder
        .send(json!({"DevelopmentStatus": {"session_id": id, "operation_id": operation}}))
        .await;
    response(holder).await
}

async fn finished(holder: &mut Holder, id: &str, operation: &str) -> Value {
    tokio::time::timeout(CHILD_LIMIT, async {
        loop {
            let row = status(holder, id, operation).await;
            if !matches!(row["state"].as_str(), Some("queued" | "running")) {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("workflow did not finish")
}

async fn wait_file(path: &Path) -> String {
    tokio::time::timeout(CHILD_LIMIT, async {
        loop {
            if let Ok(text) = std::fs::read_to_string(path)
                && !text.is_empty()
            {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stage did not write its marker")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_past_grace_reconnect_dedup_and_completed_restart() {
    let env = Env::new(Script::new()).await;
    let daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    mode(&mut holder, &id, "dangerous").await;
    let request = request(
        &env,
        "durable",
        "printf x >> \"$FIXTURE/count\"; while [ ! -f \"$FIXTURE/release\" ]; do /bin/sleep 0.1; done; printf candidate > output",
    );
    submit(&mut holder, &id, &request).await;
    assert_eq!(wait_file(&env.work_dir.join("count")).await, "x");
    drop(holder);

    // No client remains, and the stage cannot finish before we release it.
    // Exercise the real 15-second daemon grace, not a shortened test policy.
    tokio::time::sleep(Duration::from_secs(16)).await;
    let (mut holder, resumed) =
        Holder::open_with(&env, Some(&id), json!({"dangerous": true})).await;
    assert_eq!(resumed, id);
    assert_eq!(
        status(&mut holder, &id, "durable").await["state"],
        "running"
    );
    assert_eq!(submit(&mut holder, &id, &request).await["state"], "running");
    env.write_file("release", "go");
    let completed = finished(&mut holder, &id, "durable").await;
    assert_eq!(completed["state"], "succeeded", "{completed}");
    assert_eq!(completed["completed_stages"], 1);
    assert_eq!(completed["artifacts"][0]["activation_eligible"], false);
    let artifact = completed["artifacts"][0]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(artifact).unwrap(), b"candidate");
    assert!(!env.work_dir.join("output").exists());
    assert_eq!(std::fs::read(env.work_dir.join("count")).unwrap(), b"x");

    holder.leave().await;
    env.stop(daemon).await;
    let daemon = env.serve().await;
    let (mut holder, _) = Holder::open_with(&env, Some(&id), json!({"dangerous": true})).await;
    assert_eq!(status(&mut holder, &id, "durable").await, completed);
    assert_eq!(submit(&mut holder, &id, &request).await, completed);
    assert_eq!(std::fs::read(env.work_dir.join("count")).unwrap(), b"x");
    assert_eq!(std::fs::read(artifact).unwrap(), b"candidate");
    assert_eq!(env.server.request_count(), 0);
    holder.leave().await;
    env.stop(daemon).await;
}

// Linux exposes zombie state separately: a killed descendant may await the
// system reaper, but must not remain executable. The direct child must be reaped.
async fn wait_dead(pid: i32, allow_zombie: bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Ok(stat) if allow_zombie && stat.rsplit_once(") ").unwrap().1.starts_with('Z') => {
                    return;
                }
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("workflow process survived termination")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_reaps_stage_and_kills_its_descendant() {
    let env = Env::new(Script::new()).await;
    let daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    mode(&mut holder, &id, "dangerous").await;
    let request = request(
        &env,
        "cancel",
        "trap '' TERM; /bin/sleep 60 & child=$!; printf '%s %s' \"$$\" \"$child\" > \"$FIXTURE/pids\"; wait; printf unexpected > output",
    );
    submit(&mut holder, &id, &request).await;
    let pids = wait_file(&env.work_dir.join("pids")).await;
    let pids: Vec<i32> = pids
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    holder
        .send(json!({"DevelopmentCancel": {"session_id": id, "operation_id": "cancel"}}))
        .await;
    assert_eq!(response(&mut holder).await["state"], "cancelled");
    wait_dead(pids[0], false).await;
    wait_dead(pids[1], true).await;
    let row = status(&mut holder, &id, "cancel").await;
    assert_eq!(row["state"], "cancelled");
    assert_eq!(row["completed_stages"], 0);
    assert_eq!(row["artifacts"], json!([]));
    assert_eq!(env.server.request_count(), 0);
    holder.leave().await;
    env.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_death_is_terminal_unknown_not_replayed() {
    let env = Env::new(Script::new()).await;
    let mut daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    mode(&mut holder, &id, "dangerous").await;
    // exec leaves no orphaned grandchildren when the daemon is killed.
    let request = request(
        &env,
        "interrupted",
        "printf x >> \"$FIXTURE/count\"; printf '%s' \"$$\" > \"$FIXTURE/pid\"; exec /bin/sleep 60",
    );
    submit(&mut holder, &id, &request).await;
    let pid = wait_file(&env.work_dir.join("pid")).await.parse().unwrap();
    assert_eq!(
        status(&mut holder, &id, "interrupted").await["state"],
        "running"
    );
    daemon.kill().await.expect("kill isolated daemon");
    drop(holder);
    wait_dead(pid, true).await;

    let daemon = env.serve().await;
    let (mut holder, _) = Holder::open_with(&env, Some(&id), json!({"dangerous": true})).await;
    let row = status(&mut holder, &id, "interrupted").await;
    assert_eq!(row["state"], "interrupted", "{row}");
    assert!(row["detail"].as_str().unwrap().contains("unknown"));
    assert_eq!(row["artifacts"], json!([]));
    assert_eq!(submit(&mut holder, &id, &request).await, row);
    assert_eq!(std::fs::read(env.work_dir.join("count")).unwrap(), b"x");
    assert_eq!(env.server.request_count(), 0);
    holder.leave().await;
    env.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_denies_development_before_execution() {
    let env = Env::new(Script::new()).await;
    let daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    mode(&mut holder, &id, "plan").await;
    let request = request(
        &env,
        "denied",
        "printf forbidden > \"$FIXTURE/ran\"; printf candidate > output",
    );
    holder
        .send(json!({"DevelopmentSubmit": {"session_id": id, "request": request}}))
        .await;
    let error = holder.until("Error").await;
    assert!(
        error["message"].as_str().unwrap().contains("refused"),
        "{error}"
    );
    // A status lookup must fail too: denial must not admit a durable record.
    holder
        .send(json!({"DevelopmentStatus": {"session_id": id, "operation_id": "denied"}}))
        .await;
    holder.until("Error").await;
    assert!(!env.work_dir.join("ran").exists());
    assert_eq!(env.server.request_count(), 0);
    holder.leave().await;
    env.stop(daemon).await;
}
