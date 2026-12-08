//! The input owner before a handoff reclaims input after it.

use super::*;
use crate::bus::AttachClient;
use rb_ipc::ClientKind;
use std::time::Duration;

fn tui(instance: &str) -> AttachClient {
    AttachClient {
        kind: ClientKind::Tui,
        instance: Some(instance.to_string()),
        pid: None,
        name: String::new(),
    }
}

async fn open(app: &Arc<Engine>, resume: Option<String>, cwd: &str) -> String {
    app.open_session(
        resume,
        "anthropic".into(),
        "claude-sonnet-4-5".into(),
        cwd.into(),
    )
    .await
    .unwrap()
    .into_iter()
    .find_map(|e| match e {
        ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
        _ => None,
    })
    .expect("SessionOpened")
}

/// Attach `first` then `second` to the session's bus and say which of them
/// got the input.
async fn attach_pair(app: &Engine, id: &str, first: &str, second: &str) -> (bool, bool) {
    let bus = app.get_bus(id).await.expect("bus");
    let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
    let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
    let first = bus.attach_as(tx1, tui(first));
    let second = bus.attach_as(tx2, tui(second));
    (first.is_input_owner, second.is_input_owner)
}

/// Checkpoint a daemon whose session `tui` owns, and return the config the
/// daemon that takes over starts from, with the session's id.
async fn checkpointed_owner() -> (rb_testing::TestDir, crate::config::AppConfig, String) {
    let dir = rb_testing::TestDir::new();
    let config = crate::testing::fake_config_in(&dir, &["anthropic"]);
    let cwd = dir.to_string_lossy().into_owned();
    let old = Arc::new(build_engine(config.clone()).unwrap());
    let id = open(&old, None, &cwd).await;
    let (owner, observer) = {
        let bus = old.get_bus(&id).await.unwrap();
        let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        (
            bus.attach_as(tx1, tui("tui")),
            bus.attach_as(tx2, tui("attach")),
        )
    };
    assert!(owner.is_input_owner);
    assert!(!observer.is_input_owner);

    let generation = old.begin_handoff().unwrap();
    old.drain_handoff(generation, Duration::from_secs(5))
        .await
        .unwrap();
    old.flush_handoff(generation).await.unwrap();
    (dir, config, id)
}

#[tokio::test]
async fn checkpoint_writes_the_owner_instance_of_each_session() {
    let (dir, _config, id) = checkpointed_owner().await;
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("handoff/owners.json")).unwrap()).unwrap();
    assert_eq!(written, serde_json::json!({ id: "tui" }));
}

#[tokio::test]
async fn the_previous_owner_reclaims_input_even_when_another_client_attaches_first() {
    let (dir, config, id) = checkpointed_owner().await;
    let cwd = dir.to_string_lossy().into_owned();

    // The session opens after the owners are restored, as when the first
    // client to reconnect resumes it.
    let new = Arc::new(build_engine(config.clone()).unwrap());
    new.restore_handoff_owners();
    assert!(
        !dir.join("handoff/owners.json").exists(),
        "restoring takes the file"
    );
    open(&new, Some(id.clone()), &cwd).await;
    assert_eq!(
        attach_pair(&new, &id, "attach", "tui").await,
        (false, true),
        "the read-only client attached first"
    );
}

#[tokio::test]
async fn owners_restore_onto_a_session_that_is_already_open() {
    let (dir, config, id) = checkpointed_owner().await;
    let cwd = dir.to_string_lossy().into_owned();

    let new = Arc::new(build_engine(config).unwrap());
    open(&new, Some(id.clone()), &cwd).await;
    new.restore_handoff_owners();
    assert_eq!(attach_pair(&new, &id, "attach", "tui").await, (false, true));
}

#[tokio::test]
async fn without_restoring_the_first_attacher_owns_input() {
    let (dir, config, id) = checkpointed_owner().await;
    let cwd = dir.to_string_lossy().into_owned();

    let new = Arc::new(build_engine(config).unwrap());
    open(&new, Some(id.clone()), &cwd).await;
    assert_eq!(attach_pair(&new, &id, "attach", "tui").await, (true, false));
}

#[tokio::test]
async fn restored_owners_lapse_after_their_deadline() {
    let (dir, config, id) = checkpointed_owner().await;
    let cwd = dir.to_string_lossy().into_owned();

    let new = Arc::new(build_engine(config).unwrap());
    new.restore_handoff_owners();
    // The deadline has passed by the time the session opens.
    new.sessions.hold_handoff_owners(
        [(id.clone(), "tui".to_string())].into(),
        std::time::Instant::now() - Duration::from_millis(1),
    );
    open(&new, Some(id.clone()), &cwd).await;
    assert_eq!(attach_pair(&new, &id, "attach", "tui").await, (true, false));
}
