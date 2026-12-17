//! `--resume` with no id: one saved session is the one to resume, several
//! are a choice for the session picker.

use super::tests::{make_runtime_with_client, next_request};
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
        copied_turns: None,
        checkout: None,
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
    let id = uuid::Uuid::new_v4().to_string();
    let choice = runtime.resume_choice(Some(id.clone())).await.unwrap();
    assert_eq!(choice, (Some(id), false));
    assert_eq!(runtime.resume_choice(None).await.unwrap(), (None, false));
    drop(runtime);
    assert!(rx.await.is_err(), "no ListSessions was sent");
}

type Opens = std::sync::Arc<std::sync::Mutex<Vec<(Option<String>, bool, bool)>>>;

/// A daemon that lists two saved sessions and opens whichever one it is
/// asked for, noting each open's `(resume, dangerous, unlock)`.
fn session_daemon(mut daemon: rb_client::link::MemoryDaemon) -> Opens {
    let opens = Opens::default();
    let record = opens.clone();
    tokio::spawn(async move {
        while let Some((id, request)) = next_request(&mut daemon).await {
            match request {
                ClientRequest::ListSessions { .. } => {
                    let sessions = (0..2)
                        .map(|i| summary(&format!("s{i}"), "t", "p", "/w", i as u64))
                        .collect();
                    daemon.reply(id, vec![ServerEvent::SessionList { sessions }]);
                }
                ClientRequest::OpenSession {
                    resume,
                    dangerous,
                    unlock,
                    ..
                } => {
                    let session_id = resume.clone().unwrap_or_default();
                    record.lock().unwrap().push((resume, dangerous, unlock));
                    daemon.reply(
                        id,
                        vec![ServerEvent::SessionOpened {
                            earlier: 0,
                            session_id,
                            messages: Vec::new(),
                            permission_mode: "dangerous".into(),
                            mode_stamp: None,
                            usage_total: Default::default(),
                            last_context_tokens: 0,
                            session_cost: None,
                            working_dir: None,
                            provider: None,
                            model: None,
                            reasoning_effort: None,
                            context_window: None,
                            config_paths: Vec::new(),
                            plugins: None,
                            project: None,
                        }],
                    );
                }
                _ => {}
            }
        }
    });
    opens
}

fn known_model(runtime: &mut TuiRuntime) {
    runtime.snapshot.provider.current = Some("p".into());
    runtime.snapshot.model.current = Some("m".into());
}

/// Open the session picker and let its list arrive.
async fn open_session_picker(runtime: &mut TuiRuntime) {
    runtime.lua.open_builtin_picker("session").unwrap();
    for _ in 0..20 {
        runtime.pump_ui_effects().await.unwrap();
        if let Ok(Some(event)) = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            runtime.client.next_event(),
        )
        .await
        {
            runtime.handle_server_event(event).await.unwrap();
        }
        if runtime
            .lua_ui
            .overlays
            .first()
            .is_some_and(|o| !o.shown.is_empty())
        {
            return;
        }
    }
    panic!("the session picker never showed its list");
}

async fn press_enter(runtime: &mut TuiRuntime) {
    runtime
        .picker_key(
            0,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
        )
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
}

/// Choosing a session in the startup picker of `--resume --dangerous` opens
/// that session with the flag: the whole path, from the picker's Enter to the
/// request the daemon gets.
#[tokio::test]
async fn the_session_picked_in_the_startup_picker_opens_with_the_launch_flag() {
    let (client, daemon) = rb_client::link::memory_link(super::tests::TEST_BUILD);
    let opens = session_daemon(daemon);
    let mut runtime = make_runtime_with_client(client);
    known_model(&mut runtime);
    runtime.launch_wait = LaunchWait::Picker(None);
    open_session_picker(&mut runtime).await;
    assert!(matches!(runtime.launch_wait, LaunchWait::Picker(Some(_))));
    runtime
        .picker_key(
            0,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
        )
        .await
        .unwrap();
    assert_eq!(runtime.launch_wait, LaunchWait::Picked);
    runtime.pump_ui_effects().await.unwrap();

    let opens = opens.lock().unwrap().clone();
    assert_eq!(opens.len(), 1, "{opens:?}");
    assert!(
        opens[0].0.is_some() && opens[0].1 && !opens[0].2,
        "{opens:?}"
    );
    assert_eq!(runtime.launch_wait, LaunchWait::None);
    assert!(runtime.unlock);
}

/// The startup picker can vanish without being closed: a daemon blip clears
/// the overlays, and so does a rebuilt UI VM. A session picker that opens
/// after that has the same id and is not the startup picker, so a pick from
/// it carries no flag.
#[tokio::test]
async fn a_picker_that_replaces_a_vanished_startup_picker_cannot_carry_the_flag() {
    for how in ["host_replaced", "overlays_cleared"] {
        let (client, daemon) = rb_client::link::memory_link(super::tests::TEST_BUILD);
        let opens = session_daemon(daemon);
        let mut runtime = make_runtime_with_client(client);
        known_model(&mut runtime);
        runtime.launch_wait = LaunchWait::Picker(None);
        open_session_picker(&mut runtime).await;
        assert!(matches!(runtime.launch_wait, LaunchWait::Picker(Some(_))));

        // The picker is gone, and nobody closed it.
        match how {
            "host_replaced" => runtime.lua_ui.host_replaced(),
            _ => runtime.lua_ui.overlays.clear(),
        }
        runtime.lua.forget_overlay("session");

        // An ordinary /resume opens the same picker, and a pick is made.
        open_session_picker(&mut runtime).await;
        press_enter(&mut runtime).await;
        let opens = opens.lock().unwrap().clone();
        assert_eq!(opens.len(), 1, "{how}: {opens:?}");
        assert!(!opens[0].1 && !opens[0].2, "{how}: {opens:?}");
        assert!(!runtime.unlock, "{how}");
    }
}

#[tokio::test]
async fn resume_resolves_exact_titles_and_refuses_ambiguous_names() {
    let (_dir, mut rt, rx) = runtime_with_saved_sessions(1).await;
    assert_eq!(
        rt.resume_choice(Some("t".into())).await.unwrap(),
        (Some("s0".into()), false)
    );
    assert!(matches!(
        rx.await.unwrap(),
        ClientRequest::ListSessions {
            directory: None,
            ..
        }
    ));
    let (_dir, mut rt, _) = runtime_with_saved_sessions(2).await;
    let error = rt
        .resume_choice(Some("t".into()))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("ambiguous") && error.contains("s0") && error.contains("s1"));
    let list = vec![
        summary("a", "my important session", "", "/w", 1),
        summary("b", "a", "", "/x", 2),
    ];
    for target in ["my important session", " my   important session ", "a"] {
        assert_eq!(
            rb_client::resolve_resume(list.clone(), target)
                .unwrap()
                .unwrap()
                .id,
            "a"
        );
    }
    assert!(
        rb_client::resolve_resume(list, "important")
            .unwrap()
            .is_none()
    );
}

#[test]
fn exit_line_is_a_standalone_shell_command() {
    use super::lifecycle::resume_command;
    assert_eq!(resume_command("a-b"), "rustbucket --resume a-b");
    assert_eq!(resume_command("-help"), "rustbucket --resume=-help");
    assert_eq!(resume_command("a'b"), r"rustbucket --resume 'a'\''b'");
}
