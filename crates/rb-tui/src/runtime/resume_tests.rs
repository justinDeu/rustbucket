//! `--resume` with no id: one saved session is the one to resume, several
//! are a choice for the session picker.

use super::tests::make_runtime_with_client;
use super::*;
use rb_ipc::SessionSummary;
use rb_schema::session::SessionTitle;

fn summary(id: &str, title: &str, preview: &str, dir: &str, updated_at: u64) -> SessionSummary {
    SessionSummary {
        id: id.to_string(),
        created_at: updated_at,
        updated_at,
        provider_name: "p".to_string(),
        model_name: "m".to_string(),
        working_dir: Some(dir.to_string()),
        message_count: 4,
        title: (!title.is_empty()).then(|| SessionTitle::user(title)),
        first_prompt: format!("first prompt of {id}"),
        preview: preview.to_string(),
        parent_id: None,
        forked_from: None,
        clients: 0,
    }
}

async fn runtime_with_saved_sessions(
    count: usize,
) -> (
    tempfile::TempDir,
    TuiRuntime,
    tokio::sync::oneshot::Receiver<ClientRequest>,
) {
    let (client, mut daemon) = rb_client::link::memory_link(super::tests::TEST_BUILD);
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut tx = Some(tx);
        while let Some((id, request)) = daemon.next_request().await {
            if let Some(tx) = tx.take() {
                let _ = tx.send(request);
            }
            let sessions = (0..count)
                .map(|i| summary(&format!("s{i}"), "t", "p", "/w", i as u64))
                .collect();
            daemon.reply(id, vec![ServerEvent::SessionList { sessions }]);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    (dir, make_runtime_with_client(client), rx)
}

#[tokio::test]
async fn resume_without_an_id_opens_the_picker_when_several_sessions_exist() {
    let (_dir, mut runtime, rx) = runtime_with_saved_sessions(2).await;
    let choice = runtime.resume_choice(Some(String::new())).await.unwrap();
    assert_eq!(choice, (None, true));
    match rx.await.unwrap() {
        ClientRequest::ListSessions { directory, .. } => {
            let cwd = std::env::current_dir().unwrap();
            assert_eq!(directory.as_deref(), Some(cwd.to_str().unwrap()));
        }
        other => panic!("expected ListSessions, got {other:?}"),
    }
}

#[tokio::test]
async fn resume_without_an_id_takes_the_only_session_without_a_picker() {
    for count in [0, 1] {
        let (_dir, mut runtime, _rx) = runtime_with_saved_sessions(count).await;
        let choice = runtime.resume_choice(Some(String::new())).await.unwrap();
        assert_eq!(choice, (Some(String::new()), false), "{count} sessions");
    }
}

#[tokio::test]
async fn resume_with_an_id_or_without_the_flag_never_asks_the_daemon() {
    let (_dir, mut runtime, rx) = runtime_with_saved_sessions(5).await;
    let choice = runtime.resume_choice(Some("abc".into())).await.unwrap();
    assert_eq!(choice, (Some("abc".to_string()), false));
    assert_eq!(runtime.resume_choice(None).await.unwrap(), (None, false));
    drop(runtime);
    assert!(rx.await.is_err(), "no ListSessions was sent");
}
