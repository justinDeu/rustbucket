//! What a session's clients are told of each other: who joined, who left,
//! who views which child, and who detached whom.

use super::*;
use crate::Release;
use crate::bus::AttachClient;
use crate::testing::{FnProvider, fake_config, test_session, text};
use rb_ipc::{ClientKind, ClientRef};

type Inbox = tokio::sync::mpsc::UnboundedReceiver<Arc<rb_ipc::ServerMessage>>;

fn mailbox() -> (bus::Writer, Inbox) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (tx.into(), rx)
}

fn attach_of(name: &str, pid: Option<i32>) -> AttachClient {
    AttachClient {
        kind: ClientKind::Tui,
        instance: None,
        pid,
        name: name.to_string(),
    }
}

/// Every event waiting in `inbox`.
fn heard(inbox: &mut Inbox) -> Vec<ServerEvent> {
    let mut events = Vec::new();
    while let Ok(message) = inbox.try_recv() {
        events.extend(message.to_server_events());
    }
    events
}

/// A joining client is announced to the others and not to itself, a focus
/// change and a departure go to everyone left, and a hold kept for a client
/// that went away is listed as it was, then goes when its process is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_are_told_who_joins_leaves_and_looks_where() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let bus = s.app.get_bus(&s.id).await.unwrap();
    let (tx, mut first_inbox) = mailbox();
    let first = s
        .app
        .attach_as(&s.id, tx, attach_of("first", Some(10)))
        .await
        .unwrap();
    assert!(heard(&mut first_inbox).is_empty(), "nobody to tell yet");

    let (tx, mut second_inbox) = mailbox();
    let second = s
        .app
        .attach_as(&s.id, tx, attach_of("second", Some(7)))
        .await
        .unwrap();
    let joined = heard(&mut first_inbox);
    let [ServerEvent::ClientAttached { client, session_id }] = joined.as_slice() else {
        panic!("the first client hears the second join: {joined:?}");
    };
    assert_eq!(session_id, &s.id);
    assert_eq!(
        (
            client.id,
            client.name.as_str(),
            client.owns_input,
            client.pid
        ),
        (second.client_id, "second", false, Some(7))
    );
    assert!(client.attached_at > 0);
    assert!(
        heard(&mut second_inbox)
            .iter()
            .all(|event| !matches!(event, ServerEvent::ClientAttached { .. })),
        "the client that joined starts from its list, not from its own join"
    );

    // Looking at a child is announced to both, and once.
    bus.set_focus(second.client_id, Some("child-1".to_string()));
    bus.set_focus(second.client_id, Some("child-1".to_string()));
    let focused = |inbox: &mut Inbox| {
        heard(inbox)
            .into_iter()
            .filter_map(|event| match event {
                ServerEvent::ClientFocused {
                    client_id, focus, ..
                } => Some((client_id, focus)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let expected = vec![(second.client_id, Some("child-1".to_string()))];
    assert_eq!(focused(&mut first_inbox), expected);
    assert_eq!(focused(&mut second_inbox), expected);
    // A view that ended after another one opened leaves the new one alone.
    bus.clear_focus_of(second.client_id, "child-0");
    assert!(focused(&mut first_inbox).is_empty());
    bus.clear_focus_of(second.client_id, "child-1");
    assert_eq!(focused(&mut first_inbox), [(second.client_id, None)]);
    heard(&mut second_inbox);

    // The second client is cut off while its process lives: the hold takes
    // its place in the list, as it was.
    assert!(
        s.app
            .hold_for_return(&s.id, second.client_id, None, Some(7))
            .await
            .is_some()
    );
    let events = heard(&mut first_inbox);
    let hold = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::ClientAttached { client, .. } => Some(client.clone()),
            _ => None,
        })
        .expect("the hold is listed");
    assert!(hold.return_hold && !hold.owns_input);
    assert_eq!((hold.name.as_str(), hold.pid), ("second", Some(7)));
    assert!(events.iter().any(|event| matches!(
        event,
        ServerEvent::ClientDetached { client_id, .. } if *client_id == second.client_id
    )));
    let listed: Vec<_> = bus
        .client_infos()
        .into_iter()
        .map(|c| (c.id, c.return_hold))
        .collect();
    assert_eq!(listed, [(first.client_id, false), (hold.id, true)]);

    // Its process attaches again, which takes the hold over.
    let (tx, _third_inbox) = mailbox();
    let back = s
        .app
        .attach_as(&s.id, tx, attach_of("second", Some(7)))
        .await
        .unwrap();
    s.app.claim_return(&s.id, Some(7)).await;
    let events = heard(&mut first_inbox);
    assert!(events.iter().any(|event| matches!(
        event,
        ServerEvent::ClientDetached { client_id, .. } if *client_id == hold.id
    )));
    let listed: Vec<_> = bus.client_infos().into_iter().map(|c| c.id).collect();
    assert_eq!(listed, [first.client_id, back.client_id]);

    // A client that leaves is gone from the others' lists.
    assert_eq!(
        s.app.release_client(&s.id, back.client_id).await,
        Release::Kept
    );
    assert_eq!(
        heard(&mut first_inbox)
            .into_iter()
            .filter_map(|event| match event {
                ServerEvent::ClientDetached { client_id, .. } => Some(client_id),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [back.client_id]
    );
}

/// The client another one detaches hears who did it, a hold has no one to
/// tell, and the session stays while anything else holds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detached_client_hears_who_detached_it() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let (tx, mut owner_inbox) = mailbox();
    let owner = s
        .app
        .attach_as(&s.id, tx, attach_of("owner", Some(10)))
        .await
        .unwrap();
    let (tx, mut viewer_inbox) = mailbox();
    let viewer = s
        .app
        .attach_as(&s.id, tx, attach_of("viewer", Some(11)))
        .await
        .unwrap();
    heard(&mut owner_inbox);
    heard(&mut viewer_inbox);

    let by = ClientRef {
        kind: ClientKind::Client,
        name: "rustbucket-cli".into(),
        pid: Some(99),
    };
    let record = s
        .app
        .tell_detached(&s.id, viewer.client_id, by.clone())
        .await
        .unwrap();
    assert_eq!(
        (record.id, record.name.as_str()),
        (viewer.client_id, "viewer")
    );
    assert_eq!(
        s.app.release_client(&s.id, viewer.client_id).await,
        Release::Kept,
        "the owner still holds the session"
    );
    let told = heard(&mut viewer_inbox);
    assert!(
        matches!(told.as_slice(), [ServerEvent::Detached { by: who, .. }] if *who == by),
        "{told:?}"
    );
    assert_eq!(by.describe(), "rustbucket-cli (pid 99)");
    assert!(
        heard(&mut owner_inbox)
            .iter()
            .all(|event| !matches!(event, ServerEvent::Detached { .. })),
        "only the one detached is told"
    );
    assert!(
        !s.app
            .get_bus(&s.id)
            .await
            .unwrap()
            .has_client(viewer.client_id)
    );

    // Naming a client the session has not is refused, and so is a session
    // that is not live.
    assert!(
        s.app
            .tell_detached(&s.id, 9_999_999, by.clone())
            .await
            .is_err()
    );
    assert!(
        s.app
            .tell_detached("no-session", owner.client_id, by)
            .await
            .is_err()
    );
}

/// A session is announced live once it can be listed, not before its start
/// hooks have run: a client that lists the sessions on the notice finds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_is_announced_live_after_it_can_be_listed() {
    struct PauseStart {
        armed: std::sync::atomic::AtomicBool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl rb_agent::hooks::Hooks for PauseStart {
        async fn session_start(&self, _: &rb_schema::hook::SessionStartCtx) {
            if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
        }
    }
    let dir = TestDir::new();
    let pause = Arc::new(PauseStart {
        armed: false.into(),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let app = Arc::new(
        crate::testing::build_engine_with_hooks(
            crate::testing::fake_config_in(&dir, &["anthropic"]),
            pause.clone(),
        )
        .unwrap(),
    );
    let cwd = dir.to_string_lossy().into_owned();
    let first = app
        .open_session(None, "anthropic".into(), "model".into(), cwd.clone())
        .await
        .unwrap();
    let first = super::mode_persistence::opened_mode(&first).0.to_string();
    let (tx, mut inbox) = mailbox();
    app.attach_as(&first, tx, ClientKind::Tui).await.unwrap();

    pause.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let opening = tokio::spawn({
        let app = app.clone();
        async move {
            app.open_session(None, "anthropic".into(), "model".into(), cwd)
                .await
        }
    });
    pause.entered.notified().await;
    assert!(
        heard(&mut inbox)
            .iter()
            .all(|event| !matches!(event, ServerEvent::SessionLive { .. })),
        "nothing is announced while the session starts"
    );
    assert_eq!(
        app.live_sessions(None).await.len(),
        1,
        "it cannot be listed yet"
    );
    pause
        .armed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    pause.release.notify_one();
    let second = opening.await.unwrap().unwrap();
    let second = super::mode_persistence::opened_mode(&second).0.to_string();
    let live = heard(&mut inbox)
        .into_iter()
        .find_map(|event| match event {
            ServerEvent::SessionLive { session_id } => Some(session_id),
            _ => None,
        })
        .expect("announced once opened");
    assert_eq!(live, second);
    assert!(app.live_sessions(None).await.iter().any(|s| s.id == second));
}

/// A client that joins while another one takes the list is in the list or
/// told after it, never lost between: the list is taken and queued with the
/// roster held still.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_join_during_a_list_is_told_after_it() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let bus = s.app.get_bus(&s.id).await.unwrap();
    let (tx, mut joiner_inbox) = mailbox();
    let joiner = s
        .app
        .attach_as(&s.id, tx.clone(), attach_of("joiner", None))
        .await
        .unwrap();
    heard(&mut joiner_inbox);

    // A third client is attached on the bus but not yet announced when the
    // list is taken. Its announcement starts from inside the list, and has
    // to wait for the roster.
    let (late_tx, _late_inbox) = mailbox();
    let late = bus.attach_as(late_tx, attach_of("late", None));
    let (signal, start) = std::sync::mpsc::channel::<()>();
    let announcer = {
        let bus = bus.clone();
        std::thread::spawn(move || {
            start.recv().expect("the list started");
            bus.announce_attached(late.client_id);
        })
    };
    let listed = bus.with_roster(|clients| {
        signal.send(()).expect("start the announcer");
        tx.send(Arc::new(rb_ipc::ServerMessage::Push {
            event: ServerEvent::Info {
                message: "the list".into(),
            },
        }));
        clients.into_iter().map(|c| c.id).collect::<Vec<_>>()
    });
    announcer
        .join()
        .expect("the announcer ends once the list is out");
    assert_eq!(listed, [joiner.client_id], "the late client is not in it");
    let order: Vec<String> = heard(&mut joiner_inbox)
        .into_iter()
        .filter_map(|event| match event {
            ServerEvent::Info { .. } => Some("list".to_string()),
            ServerEvent::ClientAttached { client, .. } => Some(client.name),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["list", "late"], "told after the list that lacks it");
}

/// The input of a client that leaves goes to the interactive client attached
/// the longest, which hears it. A headless run is not given it, and an input
/// promised to a client coming back is kept for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_input_of_a_client_that_leaves_goes_to_the_oldest_interactive_one() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let bus = s.app.get_bus(&s.id).await.unwrap();
    let attach = |kind, name: &str| AttachClient {
        kind,
        instance: Some(format!("{name}-instance")),
        pid: None,
        name: name.to_string(),
    };
    let (tx, mut owner_inbox) = mailbox();
    let owner = s
        .app
        .attach_as(&s.id, tx, attach(ClientKind::Tui, "owner"))
        .await
        .unwrap();
    let (tx, mut run_inbox) = mailbox();
    s.app
        .attach_as(&s.id, tx, attach(ClientKind::Headless, "run"))
        .await
        .unwrap();
    let (tx, mut older_inbox) = mailbox();
    let older = s
        .app
        .attach_as(&s.id, tx, attach(ClientKind::Client, "older"))
        .await
        .unwrap();
    let (tx, mut newer_inbox) = mailbox();
    let newer = s
        .app
        .attach_as(&s.id, tx, attach(ClientKind::Tui, "newer"))
        .await
        .unwrap();
    assert!(bus.is_input_owner(owner.client_id));
    for inbox in [
        &mut owner_inbox,
        &mut run_inbox,
        &mut older_inbox,
        &mut newer_inbox,
    ] {
        heard(inbox);
    }

    s.app.release_client(&s.id, owner.client_id).await;
    assert!(bus.is_input_owner(older.client_id), "the longest attached");
    assert_eq!(bus.owner_instance().as_deref(), Some("older-instance"));
    let changed = |events: &[ServerEvent]| {
        events.iter().any(|event| {
            matches!(event, ServerEvent::InputOwnerChanged { client_id, .. }
                if *client_id == older.client_id)
        })
    };
    let told = heard(&mut newer_inbox);
    assert!(changed(&told), "{told:?}");
    let told = heard(&mut older_inbox);
    assert!(changed(&told), "{told:?}");
    assert!(
        told.iter()
            .any(|event| matches!(event, ServerEvent::Info { message }
            if message.contains("own this session's input"))),
        "the new owner is told so: {told:?}"
    );
    let infos = bus.client_infos();
    assert_eq!(
        infos
            .iter()
            .map(|c| (c.name.as_str(), c.owns_input))
            .collect::<Vec<_>>(),
        [("run", false), ("older", true), ("newer", false)]
    );

    // The next one in line, with a headless run left out, is the newer one.
    s.app.release_client(&s.id, older.client_id).await;
    assert!(bus.is_input_owner(newer.client_id));

    // An input promised to a client that is coming back is not handed on.
    // test-lint: allow(instant-now): the reservation's deadline is an `Instant` the bus compares.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3600);
    bus.reserve_owner("coming-back".to_string(), until);
    let (tx, _inbox) = mailbox();
    s.app
        .attach_as(&s.id, tx, attach(ClientKind::Tui, "spare"))
        .await
        .unwrap();
    s.app.release_client(&s.id, newer.client_id).await;
    assert!(!bus.has_input_owner(), "kept for the instance coming back");
}

/// A hold kept for a client that went away, and the input kept for its
/// instance, end with its process: the viewer attached is handed the input,
/// or a call waiting for an answer would wait for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_input_kept_for_a_client_whose_process_is_gone_goes_to_the_viewer() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let bus = s.app.get_bus(&s.id).await.unwrap();
    let of_process = |name: &str, pid| AttachClient {
        kind: ClientKind::Tui,
        instance: Some(format!("{name}-instance")),
        pid: Some(pid),
        name: name.to_string(),
    };
    let (tx, _owner_inbox) = mailbox();
    let owner = s
        .app
        .attach_as(&s.id, tx, of_process("owner", 7))
        .await
        .unwrap();
    let (tx, mut viewer_inbox) = mailbox();
    let viewer = s
        .app
        .attach_as(&s.id, tx, of_process("viewer", 9))
        .await
        .unwrap();
    heard(&mut viewer_inbox);

    // The owner is cut off while its process lives: the input waits for it.
    let hold = s
        .app
        .hold_for_return(
            &s.id,
            owner.client_id,
            Some("owner-instance".into()),
            Some(7),
        )
        .await
        .expect("a hold");
    assert!(!bus.has_input_owner(), "kept for the instance");

    // Its process exits: the hold is let go of.
    s.app.release_client(&s.id, hold).await;
    assert!(bus.is_input_owner(viewer.client_id));
    assert!(heard(&mut viewer_inbox).iter().any(|event| matches!(
        event,
        ServerEvent::InputOwnerChanged { client_id, .. } if *client_id == viewer.client_id
    )));
}

/// A client cut off whose process holds the session on a new connection
/// already: the input it owned goes to that connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_off_client_hands_its_input_to_its_own_new_connection() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let bus = s.app.get_bus(&s.id).await.unwrap();
    let of_process = |pid| AttachClient {
        kind: ClientKind::Tui,
        instance: Some("tui-instance".into()),
        pid: Some(pid),
        name: "tui".to_string(),
    };
    let (tx, _old_inbox) = mailbox();
    let old = s.app.attach_as(&s.id, tx, of_process(7)).await.unwrap();
    // The process came back on a new connection before the old one's end.
    let (tx, _new_inbox) = mailbox();
    let new = s.app.attach_as(&s.id, tx, of_process(7)).await.unwrap();
    assert!(!bus.is_input_owner(new.client_id), "read-only so far");

    assert!(
        s.app
            .hold_for_return(&s.id, old.client_id, Some("tui-instance".into()), Some(7))
            .await
            .is_none(),
        "its own process holds the session already"
    );
    assert!(bus.is_input_owner(new.client_id));
}
