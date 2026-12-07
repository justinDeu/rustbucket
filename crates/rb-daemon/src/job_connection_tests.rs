//! Tests that drive the real connection loop over a socket pair for live
//! shell output and background jobs: what a client sees on the wire when a
//! command streams, when a job starts and ends, and when it asks to list or
//! stop jobs.

use super::*;
use rb_engine_testing::{FnProvider, fake_config, test_session, text, tool_calls};
use rb_ipc::{JobInfo, JobStatus};
use rb_schema::transcript::ContentBlock;
use serde_json::json;
use std::time::{Duration, Instant};
use tokio::io::Lines;
use tokio::net::unix::OwnedReadHalf;

const PROMPT: Duration = Duration::from_secs(2);
const TURN: Duration = Duration::from_secs(20);

/// A protocol 2 client that reads what the daemon sends as the protocol 1
/// events each message stands for, in the order they came.
struct Client {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: tokio::net::unix::OwnedWriteHalf,
    said_hello: bool,
    next_id: u64,
    pending: std::collections::VecDeque<ServerEvent>,
    /// Makes the stream's short lines whole, as a client's reader does.
    resolver: rb_ipc::stream::Resolver,
}

impl Client {
    fn connect(app: &SharedApp) -> Self {
        let (client, server) = UnixStream::pair().expect("socket pair");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let app = app.clone();
        let active_turns = app.active_turns();
        tokio::spawn(async move {
            let _ = handle_connection(
                server,
                app,
                Arc::new(shutdown_tx),
                shutdown_rx,
                active_turns,
                Arc::new(AtomicUsize::new(1)),
                Arc::from("0.1.0+test"),
                ConnLimits::default(),
            )
            .await;
        });
        let (read, writer) = client.into_split();
        Self {
            lines: BufReader::new(read).lines(),
            writer,
            said_hello: false,
            next_id: 0,
            pending: Default::default(),
            resolver: Default::default(),
        }
    }

    async fn write(&mut self, message: &ClientMessage) {
        let line = encode_line(message).expect("serialize message");
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write message");
    }

    async fn send(&mut self, request: ClientRequest) {
        if !self.said_hello {
            self.said_hello = true;
            self.write(&ClientMessage::Hello(rb_ipc::Hello {
                protocol: rb_ipc::PROTOCOL_VERSION,
                client: "test".into(),
                client_kind: Default::default(),
                instance: None,
            }))
            .await;
        }
        self.next_id += 1;
        let id = self.next_id;
        self.write(&ClientMessage::Request { id, request }).await;
    }

    async fn next_within(&mut self, wait: Duration) -> Option<ServerEvent> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(event);
            }
            let line = tokio::time::timeout_at(deadline, self.lines.next_line())
                .await
                .ok()?
                .expect("read message")?;
            let message: ServerMessage = serde_json::from_str(&line).expect("parse message");
            if let Some(message) = self.resolver.read(message) {
                self.pending.extend(message.to_server_events());
            }
        }
    }

    /// Read events until one satisfies `pick`, returning it with everything
    /// read before it. Panics if `wait` passes first.
    async fn until<T>(
        &mut self,
        what: &str,
        wait: Duration,
        pick: impl Fn(&ServerEvent) -> Option<T>,
    ) -> (T, Vec<ServerEvent>) {
        let deadline = Instant::now() + wait;
        let mut skipped = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self
                .next_within(left)
                .await
                .unwrap_or_else(|| panic!("no {what} within {wait:?}; saw {skipped:?}"));
            if let Some(found) = pick(&event) {
                return (found, skipped);
            }
            skipped.push(event);
        }
    }

    async fn attach(&mut self, session_id: &str) -> Vec<ServerEvent> {
        self.send(ClientRequest::AttachSession {
            session_id: session_id.to_string(),
        })
        .await;
        let (_, before) = self
            .until("AttachAccepted", PROMPT, |e| {
                matches!(e, ServerEvent::AttachAccepted { .. }).then_some(())
            })
            .await;
        before
    }

    async fn say(&mut self, session_id: &str, content: &str) {
        self.send(ClientRequest::SendMessage {
            session_id: session_id.to_string(),
            content: content.to_string(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    }

    async fn turn_ready(&mut self) -> Vec<ServerEvent> {
        self.until("TurnReady", TURN, |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await
        .1
    }
}

fn background_sleep_script() -> Arc<FnProvider> {
    let (provider, _) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[(
            "bg",
            "shell",
            json!({ "command": "sleep 60", "run_in_background": true }),
        )]),
        1 => text("started"),
        _ => text("noted"),
    });
    provider
}

/// Output of a running command reaches the client as events while the command
/// runs, then the result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_sees_output_deltas_before_the_tool_result() {
    let (provider, _) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[(
            "call-1",
            "shell",
            json!({ "command": "echo first; sleep 0.5; echo second" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    client.say(&s.id, "go").await;
    let events = client.turn_ready().await;

    let delta_text: String = events
        .iter()
        .filter_map(|e| match e {
            ServerEvent::ToolOutputDelta {
                tool_use_id, text, ..
            } if tool_use_id == "call-1" => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(delta_text, "first\nsecond\n");
    let last_delta = events
        .iter()
        .rposition(|e| matches!(e, ServerEvent::ToolOutputDelta { .. }))
        .expect("a delta");
    let result_at = events
        .iter()
        .position(|e| {
            matches!(e, ServerEvent::MessageAdded { message }
                if message.content.iter().any(|b| matches!(b,
                    ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "call-1")))
        })
        .expect("the result");
    assert!(last_delta < result_at, "no delta after the result");
}

/// A job's start and end reach every attached client as `JobUpdated`, the
/// list answers `ListJobs`, and a kill leaves the connection reading.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_and_kill_jobs_over_the_wire() {
    let s = test_session(fake_config(), background_sleep_script(), "dangerous", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    client.say(&s.id, "go").await;
    let (job, _) = client
        .until("JobUpdated for the new job", TURN, |e| match e {
            ServerEvent::JobUpdated { job, .. } if job.status == JobStatus::Running => {
                Some(job.clone())
            }
            _ => None,
        })
        .await;
    assert_eq!(job.command, "sleep 60");
    client.turn_ready().await;

    client
        .send(ClientRequest::ListJobs {
            session_id: s.id.clone(),
        })
        .await;
    let (jobs, _) = client
        .until("JobList", PROMPT, |e| match e {
            ServerEvent::JobList { jobs, .. } => Some(jobs.clone()),
            _ => None,
        })
        .await;
    let jobs: Vec<JobInfo> = jobs;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, job.id);

    client
        .send(ClientRequest::KillJob {
            session_id: s.id.clone(),
            job_id: job.id.clone(),
        })
        .await;
    let (ended, _) = client
        .until("JobUpdated after the kill", TURN, |e| match e {
            ServerEvent::JobUpdated { job, .. } if job.status.is_terminal() => Some(job.clone()),
            _ => None,
        })
        .await;
    assert_eq!(ended.status, JobStatus::Killed);

    // The user's kill is news to the model: a wake turn follows.
    let (notice, _) = client
        .until("the job notice", TURN, |e| match e {
            ServerEvent::MessageAdded { message } => message
                .content
                .iter()
                .find(|b| matches!(b, ContentBlock::Reminder { kind, .. } if kind == "job"))
                .cloned(),
            _ => None,
        })
        .await;
    assert!(matches!(
        &notice,
        ContentBlock::Reminder { text, .. } if text.contains("status=\"killed\"")
    ));
    client.turn_ready().await;
}

/// Killing a job that is not there answers with an error and does not stop
/// the connection from reading.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killing_an_unknown_job_is_an_error_not_a_hang() {
    let s = test_session(fake_config(), background_sleep_script(), "dangerous", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    client
        .send(ClientRequest::KillJob {
            session_id: s.id.clone(),
            job_id: "job_nope".to_string(),
        })
        .await;

    let (message, _) = client
        .until("an Error", PROMPT, |e| match e {
            ServerEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .await;
    assert!(message.contains("unknown job"), "{message}");
    client.send(ClientRequest::GetVersion).await;
    client
        .until("VersionInfo", PROMPT, |e| {
            matches!(e, ServerEvent::VersionInfo { .. }).then_some(())
        })
        .await;
}

/// A client that attaches to a session with a running job starts from the
/// jobs it has now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attaching_brings_the_jobs_the_session_already_has() {
    let s = test_session(fake_config(), background_sleep_script(), "dangerous", "").await;
    let mut first = Client::connect(&s.app);
    first.attach(&s.id).await;
    first.say(&s.id, "go").await;
    first.turn_ready().await;

    let mut second = Client::connect(&s.app);
    second.attach(&s.id).await;
    let (jobs, _) = second
        .until("JobList after the attach", PROMPT, |e| match e {
            ServerEvent::JobList { jobs, .. } => Some(jobs.clone()),
            _ => None,
        })
        .await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, JobStatus::Running);
    s.app.shutdown_jobs().await;
}

/// Regression: nothing closed a session when the terminal went away, so its
/// jobs ran on. A dropped connection is the last client leaving.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_does_not_outlive_the_connection_that_started_it() {
    let s = test_session(fake_config(), background_sleep_script(), "dangerous", "").await;
    s.app.set_job_detach_grace(Duration::from_millis(300));
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client.say(&s.id, "go").await;
    client.turn_ready().await;
    assert_eq!(s.app.job_snapshot(&s.id).len(), 1);
    assert_eq!(s.app.job_snapshot(&s.id)[0].status, JobStatus::Running);

    drop(client);

    let began = Instant::now();
    loop {
        let jobs = s.app.job_snapshot(&s.id);
        if jobs.iter().all(|j| j.status != JobStatus::Running) {
            assert_eq!(jobs[0].status, JobStatus::Killed);
            break;
        }
        assert!(
            began.elapsed() < rb_testing::HANG_LIMIT,
            "the job outlived its connection"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Regression: detaching from a session, as a client does when it moves to
/// another one, stopped the session's jobs although the client stayed
/// connected. Only the last connection going away stops them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detaching_from_the_session_keeps_the_jobs_while_a_connection_lives() {
    let s = test_session(fake_config(), background_sleep_script(), "dangerous", "").await;
    s.app.set_job_detach_grace(Duration::from_millis(300));
    let mut first = Client::connect(&s.app);
    first.attach(&s.id).await;
    first.say(&s.id, "go").await;
    first.turn_ready().await;
    // A connection that watches nothing. The reply shows it is counted.
    let mut second = Client::connect(&s.app);
    second
        .send(ClientRequest::ListJobs {
            session_id: s.id.clone(),
        })
        .await;
    second
        .until("JobList", PROMPT, |e| {
            matches!(e, ServerEvent::JobList { .. }).then_some(())
        })
        .await;

    first
        .send(ClientRequest::DetachSession {
            session_id: s.id.clone(),
        })
        .await;
    first
        .until("DetachAcknowledged", PROMPT, |e| {
            matches!(e, ServerEvent::DetachAcknowledged { .. }).then_some(())
        })
        .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        s.app.job_snapshot(&s.id)[0].status,
        JobStatus::Running,
        "the client is still connected, just looking elsewhere"
    );

    drop(first);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        s.app.job_snapshot(&s.id)[0].status,
        JobStatus::Running,
        "a second connection is left"
    );

    drop(second);
    let began = Instant::now();
    while s.app.job_snapshot(&s.id)[0].status == JobStatus::Running {
        assert!(began.elapsed() < rb_testing::HANG_LIMIT, "never stopped");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(s.app.job_snapshot(&s.id)[0].status, JobStatus::Killed);
}
