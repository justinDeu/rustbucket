//! Daemon swaps with real daemons, a real supervisor and real binaries: the
//! owner's `rustbucket update --rollback`, a self-dev session's
//! `selfdev_reload`, and a candidate that does not start.
use crate::harness::{Env, Holder, Script};
use rb_daemon::control::{self, Request, Response};
use rb_daemon::handoff::binary_sha256;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const WITHIN: Duration = Duration::from_secs(60);

/// A copy of the test binary with `tag` appended: it runs the same and has
/// bytes of its own.
fn copy_of_binary(to: &Path, tag: &[u8]) -> String {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    let mut bytes = std::fs::read(env!("CARGO_BIN_EXE_rustbucket")).unwrap();
    bytes.extend_from_slice(tag);
    std::fs::write(to, bytes).unwrap();
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755)).unwrap();
    binary_sha256(to).unwrap()
}

/// What the daemon runs now.
async fn running_sha(env: &Env) -> String {
    match control::call(&env.data_dir.join("rustbucket.sock"), Request::Inspect)
        .await
        .unwrap()
    {
        Response::Identity(identity) => identity.sha256,
        other => panic!("not an identity: {other:?}"),
    }
}

async fn stop(env: &Env) {
    let stopped = env.rb(&["server", "kill", "--force"]).await;
    assert_eq!(stopped.code, Some(0), "{}", stopped.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_rollback_moves_the_daemon_with_its_session() {
    let env = Env::new(Script::new().text("before").text("after")).await;
    let bin = env.work_dir.join("bin");
    let installed = bin.join("rustbucket");
    copy_of_binary(&installed, b"installed");
    let previous = copy_of_binary(
        &PathBuf::from(format!("{}.prev", installed.display())),
        b"previous",
    );
    let mut daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "before"}}))
        .await;
    holder.until("TurnReady").await;

    let out = env
        .command_at(&installed, &["update", "--rollback"])
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("daemon moved, 1 session kept"),
        "{stdout}\n{stderr}"
    );
    tokio::time::timeout(WITHIN, daemon.wait())
        .await
        .expect("the old daemon exits")
        .unwrap();
    drop(holder);
    assert_eq!(running_sha(&env).await, previous);
    assert_eq!(binary_sha256(&installed).unwrap(), previous);

    // The session goes on in the new daemon, which tells it once.
    let (mut holder, resumed) = Holder::open(&env, Some(&id)).await;
    assert_eq!(resumed, id);
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "after"}}))
        .await;
    holder.until("TurnReady").await;
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2, "the swap replays no turn");
    assert!(requests[1].to_string().contains("handoff_continuation"));
    drop(holder);
    stop(&env).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_selfdev_reload_parks_its_turn_and_continues_on_the_new_daemon() {
    let env = Env::new(
        Script::new()
            .tool(
                "reload_1",
                "selfdev_reload",
                json!({"binary": "target/debug/rustbucket"}),
            )
            .text("running on the new build"),
    )
    .await;
    // The session's workspace is a checkout with a build of its own.
    let built = env.work_dir.join("target/debug/rustbucket");
    let candidate = copy_of_binary(&built, b"built by the agent");
    let mut daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"self_dev": true})).await;
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "reload yourself"}}))
        .await;
    let asked = holder.until("BatchApprovalRequested").await;
    let approval_id = asked["items"][0]["approval_id"]
        .as_str()
        .expect("approval id")
        .to_string();
    holder
        .send(json!({"BatchApprovalResponse": {
            "session_id": id,
            "decisions": {approval_id: {"approved": true}},
        }}))
        .await;
    tokio::time::timeout(WITHIN, daemon.wait())
        .await
        .expect("the old daemon exits for the new one")
        .unwrap();
    drop(holder);
    // The turn goes on in the new daemon.
    env.server.wait_for_requests(2).await;
    let second = env.server.requests()[1].to_string();
    assert!(second.contains("Reload complete"), "{second}");
    assert_eq!(running_sha(&env).await, candidate);
    // The continued turn ends. Watch the session before asking whether it
    // still runs, so a turn that ends in between still reaches the watcher.
    let mut watcher = Holder::connect(&env).await;
    watcher
        .send(json!({"AttachSession": {"session_id": id}}))
        .await;
    watcher.until("AttachAccepted").await;
    let busy = watcher.busy(&id).await;
    let ended = watcher
        .take_skipped()
        .iter()
        .any(|(name, _)| name == "TurnReady");
    if busy && !ended {
        watcher.until("TurnReady").await;
    }
    let record = env.store().peek(&id).await.unwrap();
    assert!(record.parked.is_none(), "the turn is no longer parked");
    let last = record.messages.last().expect("the turn's reply");
    assert!(
        format!("{:?}", last.content).contains("running on the new build"),
        "{last:?}"
    );
    // The agent's progress never reached the model: one result, the outcome.
    assert!(!second.contains("waiting"), "{second}");
    stop(&env).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_candidate_that_does_not_start_rolls_back_to_the_old_daemon() {
    let env = Env::new(Script::new().text("still here")).await;
    let bin = env.work_dir.join("bin");
    let installed = bin.join("rustbucket");
    let old = copy_of_binary(&installed, b"installed");
    // A build that describes itself and then does not start.
    let broken = PathBuf::from(format!("{}.prev", installed.display()));
    std::fs::write(
        &broken,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = server ] && [ \"$2\" = handoff ] && [ \"$3\" = describe ]; then\n\
             sha=$(sha256sum \"$0\" | cut -d' ' -f1)\n\
             printf '{{\"path\":\"%s\",\"sha256\":\"%s\",\"protocol\":{},\"provenance\":\"test\",\"reversible_checkpoint_format\":\"{}\",\"build\":\"broken\"}}\\n' \"$0\" \"$sha\"\n\
             exit 0\n\
             fi\n\
             echo 'this build does not start' >&2\n\
             exit 3\n",
            rb_ipc::PROTOCOL_VERSION,
            control::FORMAT
        ),
    )
    .unwrap();
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut daemon = env.serve().await;
    let running = running_sha(&env).await;
    let out = env
        .command_at(&installed, &["update", "--rollback"])
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("did not start"), "{stderr}");
    assert!(stderr.contains("this build does not start"), "{stderr}");
    tokio::time::timeout(WITHIN, daemon.wait())
        .await
        .expect("the old daemon exited for the candidate")
        .unwrap();
    // The old binary serves again, from the copy the swap retained.
    assert_eq!(running_sha(&env).await, running);
    let journal: serde_json::Value =
        serde_json::from_slice(&std::fs::read(env.data_dir.join("handoff/journal.json")).unwrap())
            .unwrap();
    assert_eq!(journal["phase"], "rolled_back", "{journal}");
    let (holder, _) = Holder::open(&env, None).await;
    drop(holder);
    // The failed rollback is undone: the install directory holds the binary
    // the daemon runs again.
    assert_eq!(binary_sha256(&installed).unwrap(), old);
    stop(&env).await;
}
