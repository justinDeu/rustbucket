//! A session lives while a client holds it: the edge that ends it, and the
//! window a session waits in for clients that lost their link.

use super::*;
use crate::Release;
use crate::testing::{FnProvider, fake_config, test_session, text};
use rb_ipc::ClientKind;

fn writer() -> (
    bus::Writer,
    tokio::sync::mpsc::UnboundedReceiver<Arc<rb_ipc::ServerMessage>>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (tx.into(), rx)
}

/// The last holder letting go ends a top-level session; one with another
/// holder left, a child's, and one a handoff is carrying over are kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_last_holder_leaving_a_top_level_session_ends_it() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let (first, _rx1) = writer();
    let (second, _rx2) = writer();
    let first = s
        .app
        .attach_as(&s.id, first, ClientKind::Tui)
        .await
        .unwrap();
    let (holder, _holder_inbox) = writer();
    let hold = s
        .app
        .hold_session(&s.id, ClientKind::Client, holder)
        .await
        .expect("live");
    assert_eq!(
        s.app.release_client(&s.id, first.client_id).await,
        Release::Kept
    );
    assert!(s.app.get_bus(&s.id).await.is_some(), "the hold keeps it");
    let second = s
        .app
        .attach_as(&s.id, second, ClientKind::Client)
        .await
        .unwrap();
    assert_eq!(s.app.release_client(&s.id, hold).await, Release::Kept);
    assert_eq!(s.app.session_status(&s.id).await.clients, 1);
    assert_eq!(
        s.app.release_client(&s.id, second.client_id).await,
        Release::Ended
    );
    assert!(s.app.get_bus(&s.id).await.is_none(), "the last one out");
    assert!(s.app.get_session(&s.id).await.is_none());
}

/// A daemon handing its sessions over ends none of them: its admission is
/// closed, and the daemon after it waits for their clients.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_handing_off_ends_no_session_its_last_client_left() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let (tx, _rx) = writer();
    let client = s.app.attach_as(&s.id, tx, ClientKind::Tui).await.unwrap();
    s.app.begin_handoff().expect("fence");
    assert_eq!(
        s.app.release_client(&s.id, client.client_id).await,
        Release::Fenced
    );
    assert!(s.app.get_bus(&s.id).await.is_some());
    s.app.abort_handoff();
}

/// After a handoff, or a link the daemon cut, a session waits a while for
/// its client. One nobody came back for ends then; one a client holds by
/// then, and a child, stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_nobody_came_back_for_ends_after_the_window() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let unclaimed = test_session(fake_config(), provider.clone(), "regular", "").await;
    let app = unclaimed.app.clone();
    let claimed = open_on(&app, &unclaimed).await;
    let (tx, _rx) = writer();
    app.attach_as(&claimed, tx, ClientKind::Tui).await.unwrap();
    let child = "child-of-nobody".to_string();
    app.insert_bus_for_test(&child, Arc::new(SessionBus::for_child(&child, None)))
        .await;

    app.close_unclaimed_after(
        vec![unclaimed.id.clone(), claimed.clone(), child.clone()],
        Duration::from_millis(10),
    )
    .await
    .expect("the window ran");
    assert!(
        app.get_bus(&unclaimed.id).await.is_none(),
        "nobody came back"
    );
    assert!(app.get_bus(&claimed).await.is_some(), "a client holds it");
    assert!(
        app.get_bus(&child).await.is_some(),
        "a child is its parent's"
    );
}

/// A second session of the same engine, opened in `s`'s directory.
async fn open_on(app: &Arc<Engine>, s: &crate::testing::TestSession) -> String {
    app.open_session(
        None,
        "anthropic".into(),
        "claude-sonnet-4-5".into(),
        s.work.to_string_lossy().into_owned(),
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

/// A close stops the session's turn first, as a cancel does, and waits for
/// it to free its slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_session_stops_its_turn() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let token = CancellationToken::new();
    s.app
        .active_turns
        .lock()
        .await
        .insert(s.id.clone(), token.clone());
    // The turn frees its slot once it sees the cancel.
    let turns = s.app.active_turns();
    let id = s.id.clone();
    let watched = token.clone();
    let turn = tokio::spawn(async move {
        watched.cancelled().await;
        turns.lock().await.remove(&id);
    });
    s.app.close_session(&s.id).await.unwrap();
    assert!(token.is_cancelled());
    assert!(!s.app.active_turns.lock().await.contains_key(&s.id));
    turn.await.unwrap();
}

/// A turn paused on an approval nobody answered is a turn in progress:
/// leaving the session would void the approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_paused_on_an_approval_counts_as_running() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    assert!(!s.app.session_status(&s.id).await.turn);
    s.app.pending_approvals.lock().await.insert(
        "approval-1".into(),
        PendingApproval {
            session_id: s.id.clone(),
            standing: true,
            tool_use_id: "call-1".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({"command": "true"}),
            tool_asked: true,
            scope: Vec::new(),
            settled: Vec::new(),
            turn: None,
        },
    );
    assert!(s.app.session_status(&s.id).await.turn);
}

/// What comes for a session while it closes (an attach, a status) waits for
/// the close, and then finds it closed: nothing lands on a session the close
/// is taking down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_comes_during_a_close_waits_for_it() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    // A turn the close must wait for: it frees its slot when told.
    let token = CancellationToken::new();
    s.app
        .active_turns
        .lock()
        .await
        .insert(s.id.clone(), token.clone());
    let close = {
        let app = s.app.clone();
        let id = s.id.clone();
        tokio::spawn(async move { app.close_session(&id).await })
    };
    token.cancelled().await;
    // The close has begun: it cancelled the turn and waits for its slot.
    let attach = {
        let app = s.app.clone();
        let id = s.id.clone();
        tokio::spawn(async move {
            let (tx, _rx) = writer();
            app.attach_as(&id, tx, ClientKind::Tui).await.map(|_| ())
        })
    };
    let status = {
        let app = s.app.clone();
        let id = s.id.clone();
        tokio::spawn(async move { app.session_status(&id).await })
    };
    tokio::task::yield_now().await;
    assert!(!attach.is_finished() && !status.is_finished(), "they wait");

    s.app.active_turns.lock().await.remove(&s.id);
    close.await.unwrap().unwrap();
    assert!(attach.await.unwrap().is_err(), "the session is gone");
    assert!(!status.await.unwrap().live);
}

/// A close that finds one of the same session in progress waits for it and
/// is done with it: it never tears down what an open made after the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_close_waits_for_the_first() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let token = CancellationToken::new();
    s.app
        .active_turns
        .lock()
        .await
        .insert(s.id.clone(), token.clone());
    let first = {
        let app = s.app.clone();
        let id = s.id.clone();
        tokio::spawn(async move { app.close_session(&id).await })
    };
    token.cancelled().await;
    let second = {
        let app = s.app.clone();
        let id = s.id.clone();
        tokio::spawn(async move { app.close_session(&id).await })
    };
    tokio::task::yield_now().await;
    assert!(!second.is_finished(), "it waits for the first");

    s.app.active_turns.lock().await.remove(&s.id);
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    assert!(s.app.get_bus(&s.id).await.is_none());
    assert!(!s.app.active_turns.lock().await.contains_key(&s.id));
}

fn of_process(pid: i32) -> crate::bus::AttachClient {
    crate::bus::AttachClient {
        kind: ClientKind::Tui,
        instance: None,
        pid: Some(pid),
        name: String::new(),
    }
}

/// A client cut off while another program watches the session still gets
/// a hold: the viewer's leaving does not end the session while the cut
/// client's process lives. When its own process holds the session already
/// (it came back first on a new connection), no hold is needed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_return_hold_is_kept_unless_the_process_holds_the_session_itself() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let (tx, _rx) = writer();
    let viewer = s.app.attach_as(&s.id, tx, of_process(9)).await.unwrap();
    let (tx, _rx) = writer();
    let away = s.app.attach_as(&s.id, tx, of_process(7)).await.unwrap();
    assert!(
        s.app
            .hold_for_return(&s.id, away.client_id, None, Some(7))
            .await
            .is_some(),
        "a viewer is no reason to skip the hold"
    );
    assert_eq!(
        s.app.release_client(&s.id, viewer.client_id).await,
        Release::Kept,
        "the viewer left; the hold keeps the session"
    );

    let (tx, _rx) = writer();
    let back = s.app.attach_as(&s.id, tx, of_process(7)).await.unwrap();
    s.app.claim_return(&s.id, Some(7)).await;
    let (tx, _rx) = writer();
    let old = s.app.attach_as(&s.id, tx, of_process(7)).await.unwrap();
    assert!(
        s.app
            .hold_for_return(&s.id, old.client_id, None, Some(7))
            .await
            .is_none(),
        "its own process holds it already"
    );
    assert_eq!(
        s.app.release_client(&s.id, back.client_id).await,
        Release::Ended
    );
}

/// The window a session waits in for its clients holds no engine: an engine
/// dropped meanwhile is gone, and the task ends with nothing done, so no
/// write of it outlives the engine (and the test directory under it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_unclaimed_window_does_not_keep_the_engine() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let before = Arc::strong_count(&s.app);
    let window = s
        .app
        .close_unclaimed_after(vec![s.id.clone()], Duration::from_secs(3600));
    assert_eq!(
        Arc::strong_count(&s.app),
        before,
        "the wait holds no engine"
    );
    window.abort();
}
