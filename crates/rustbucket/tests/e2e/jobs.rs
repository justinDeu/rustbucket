//! Background jobs through the real daemon: a job's exit notice reaches the
//! model, with the next request of a running turn or by waking an idle
//! session, and only once.

use crate::harness::{Env, Holder, Reply, Script};
use rb_schema::transcript::ContentBlock;
use serde_json::{Value, json};
use std::time::Duration;

/// A model that starts `command` as a job on its first request, goes on with
/// `then` once the call is answered, and says what it read of a job notice.
fn job_script(command: &'static str, then: Reply) -> Script {
    Script::with(move |_, body: &Value| {
        let text = body.to_string();
        if text.contains("<job id=") {
            Reply::Text("the job is done".into())
        } else if text.contains("call_job") {
            then.clone()
        } else {
            Reply::Tools(vec![(
                "call_job".into(),
                "shell".into(),
                json!({ "command": command, "run_in_background": true }),
            )])
        }
    })
}

async fn dangerous_mode(holder: &mut Holder, id: &str) {
    holder
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": "dangerous"}}))
        .await;
    holder.until("PermissionModeChanged").await;
}

fn job_notices(record: &rb_schema::session::SessionRecord) -> usize {
    record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter(|block| matches!(block, ContentBlock::Reminder { kind, .. } if kind == "job"))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_jobs_exit_notice_wakes_an_idle_session() {
    let env = Env::new(job_script(
        "sleep 1; echo built-ok",
        Reply::Text("started".into()),
    ))
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    dangerous_mode(&mut holder, &id).await;

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "build it in the background"}}))
        .await;
    holder.until("TurnReady").await;
    assert_eq!(
        env.server.request_count(),
        2,
        "the turn ended with the job running"
    );

    // The job ends after the session went idle: a wake turn carries it.
    env.server.wait_for_requests(3).await;
    holder.until("TurnReady").await;
    let wake = env.server.requests()[2].to_string();
    assert!(wake.contains(r#"<job id="#), "{wake}");
    assert!(wake.contains(r#"status=\"exited\""#), "{wake}");
    assert!(wake.contains("exited with code 0"), "{wake}");
    assert!(
        wake.contains("built-ok"),
        "the notice carries the last output: {wake}"
    );

    // Nothing delivers it twice.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(env.server.request_count(), 3);
    let record = env.store().peek(&id).await.expect("load the session");
    assert_eq!(
        job_notices(&record),
        1,
        "the notice is kept with the session"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_that_ends_during_a_turn_is_read_by_that_turn_without_a_wake() {
    // The model's second reply is slow, so the job ends while the turn runs.
    let then = Reply::After(
        Duration::from_millis(2500),
        Box::new(Reply::Tools(vec![(
            "call_echo".into(),
            "shell".into(),
            json!({ "command": "echo hi" }),
        )])),
    );
    let env = Env::new(job_script("sleep 0.5; echo quick-ok", then)).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    dangerous_mode(&mut holder, &id).await;

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "start it and keep going"}}))
        .await;
    holder.until("TurnReady").await;

    let requests = env.server.requests();
    assert_eq!(
        requests.len(),
        3,
        "start, the tool round, the note's request"
    );
    assert!(!requests[1].to_string().contains(r#"<job id="#));
    let last = requests[2].to_string();
    assert!(
        last.contains(r#"<job id="#) && last.contains("quick-ok"),
        "{last}"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(env.server.request_count(), 3, "no wake turn followed");
    let record = env.store().peek(&id).await.expect("load the session");
    assert_eq!(job_notices(&record), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resuming_after_disconnect_tells_the_model_what_was_running_without_relaunching_it() {
    let env = Env::new(job_script("sleep 120", Reply::Text("started".into()))).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    dangerous_mode(&mut holder, &id).await;
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "start the job"}}))
        .await;
    holder.until("TurnReady").await;
    holder.send(json!({"ListJobs": {"session_id": id}})).await;
    let started = holder.until("JobList").await;
    let job = started["jobs"][0]["id"].as_str().expect("job id");
    holder.leave().await;

    let (mut resumed, same) = Holder::open(&env, Some(&id)).await;
    assert_eq!(same, id);
    resumed.send(json!({"ListJobs": {"session_id": id}})).await;
    let list = resumed.until("JobList").await;
    assert_eq!(list["jobs"], json!([]));
    assert_eq!(env.server.request_count(), 2, "no automatic turn");
    resumed
        .send(json!({"SendMessage": {"session_id": id, "content": "What was interrupted?"}}))
        .await;
    resumed.until("TurnReady").await;
    let requests = env.server.requests();
    let request = requests[2]["messages"].to_string();
    let (_, after) = request
        .split_once("session began closing at ")
        .expect("exit reminder on the first resumed turn");
    let (timestamp, note) = after.split_once(". These are historical records.").unwrap();
    assert_eq!(timestamp.len(), 24);
    assert!(timestamp.ends_with('Z'));
    assert!(note.contains(&format!("Job {job} — sleep 120")));
    assert!(note.contains("Nothing was restarted"));
}
