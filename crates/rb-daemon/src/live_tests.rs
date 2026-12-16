//! Live sessions, their trees and their clients, over the real connection
//! loop: the list, the events that keep it current, and detaching another
//! client.

use super::session_lifetime_tests::{
    OTHER_PROCESS, connect_as_process, detach, gone, live_child, stalled_session,
};
use super::*;
use rb_ipc::ClientInfo;

/// Attach `client` to `session_id`, and say which client of the session it
/// is, as the attach's answer does.
async fn attach_as_client(client: &mut Client, session_id: &str) -> (u64, Vec<ClientInfo>) {
    client
        .send(ClientRequest::AttachSession {
            session_id: session_id.to_string(),
        })
        .await;
    let ((you, clients), _) = client
        .until("ClientList", PROMPT, |e| match e {
            ServerEvent::ClientList {
                clients,
                you: Some(you),
                ..
            } => Some((*you, clients.clone())),
            _ => None,
        })
        .await;
    (you, clients)
}

async fn live_sessions(client: &mut Client) -> Vec<rb_ipc::LiveSession> {
    client
        .send(ClientRequest::ListLive { directory: None })
        .await;
    client
        .until("LiveSessions", PROMPT, |e| match e {
            ServerEvent::LiveSessions { sessions } => Some(sessions.clone()),
            _ => None,
        })
        .await
        .0
}

async fn client_list(client: &mut Client, session_id: &str) -> Vec<ClientInfo> {
    client
        .send(ClientRequest::ListClients {
            session_id: session_id.to_string(),
        })
        .await;
    client
        .until("ClientList", PROMPT, |e| match e {
            ServerEvent::ClientList { clients, .. } => Some(clients.clone()),
            _ => None,
        })
        .await
        .0
}

/// The list shows the session with its child and its two clients, the one
/// that views the child among them. The events that keep it current come as
/// they join, look at the child, leave the view and leave.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_live_list_and_its_events_follow_the_clients() {
    let (s, gate) = stalled_session().await;
    let mut owner = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    let (owner_id, alone) = attach_as_client(&mut owner, &s.id).await;
    assert_eq!(alone.len(), 1, "the list an attach answers with");
    assert!(alone[0].owns_input && alone[0].kind == rb_ipc::ClientKind::Tui);
    let (child, task) = live_child(&s, &mut owner).await;

    // A second client joins: the first one is told, with the record.
    let mut viewer = Client::connect_as(&s.app, rb_ipc::ClientKind::Client);
    let (viewer_id, both) = attach_as_client(&mut viewer, &s.id).await;
    assert_eq!(both.len(), 2);
    let (joined, _) = owner
        .until("ClientAttached", PROMPT, |e| match e {
            ServerEvent::ClientAttached { client, .. } => Some(client.clone()),
            _ => None,
        })
        .await;
    assert_eq!(joined.id, viewer_id);
    assert_eq!(joined.name, "test");
    assert!(!joined.owns_input && joined.focus.is_none());

    // It opens the child's view: both hear it, and the list says it.
    viewer
        .send(ClientRequest::WatchChild {
            observer_id: "view".into(),
            parent_session_id: s.id.clone(),
            child_session_id: child.clone(),
        })
        .await;
    // The viewer is read-only, so the daemon refuses its watch: only the
    // client that owns the input looks at a child.
    viewer
        .until("the refusal", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservationRejected { .. }).then_some(())
        })
        .await;
    owner
        .send(ClientRequest::WatchChild {
            observer_id: "view".into(),
            parent_session_id: s.id.clone(),
            child_session_id: child.clone(),
        })
        .await;
    let (focus, _) = viewer
        .until("ClientFocused", PROMPT, |e| match e {
            ServerEvent::ClientFocused {
                client_id, focus, ..
            } if *client_id == owner_id => Some(focus.clone()),
            _ => None,
        })
        .await;
    assert_eq!(focus.as_deref(), Some(child.as_str()));

    let sessions = live_sessions(&mut viewer).await;
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    assert_eq!(
        (session.id.as_str(), session.mode.as_str()),
        (s.id.as_str(), "regular")
    );
    assert!(!session.turn);
    let rows: Vec<_> = session
        .clients
        .iter()
        .map(|c| (c.id, c.owns_input, c.focus.clone()))
        .collect();
    assert_eq!(
        rows,
        [
            (owner_id, true, Some(child.clone())),
            (viewer_id, false, None)
        ]
    );
    assert_eq!(session.children.len(), 1, "{:?}", session.children);
    assert_eq!(session.children[0].id, child);
    assert_eq!(session.children[0].agent, "worker");
    assert_eq!(session.children[0].status, rb_ipc::AgentRunStatus::Running);
    assert!(!session.children[0].alias.is_empty());
    let alias = session.children[0].alias.clone();

    // Another view of the same child by its address, from the same client.
    owner
        .send(ClientRequest::UnwatchChild {
            observer_id: "view".into(),
        })
        .await;
    let (focus, _) = viewer
        .until("the view's end", PROMPT, |e| match e {
            ServerEvent::ClientFocused {
                client_id, focus, ..
            } if *client_id == owner_id => Some(focus.clone()),
            _ => None,
        })
        .await;
    assert_eq!(focus, None, "back at the session");
    owner
        .send(ClientRequest::WatchChild {
            observer_id: "by-alias".into(),
            parent_session_id: s.id.clone(),
            child_session_id: format!("@{alias}"),
        })
        .await;
    let (seen, _) = owner
        .until("the view by alias", PROMPT, |e| match e {
            ServerEvent::ChildObservation {
                child_session_id,
                observer_id,
                ..
            } if observer_id == "by-alias" => Some(child_session_id.clone()),
            _ => None,
        })
        .await;
    assert_eq!(seen, child, "the alias names the child of the tree");
    owner
        .send(ClientRequest::WatchChild {
            observer_id: "nobody".into(),
            parent_session_id: s.id.clone(),
            child_session_id: "@nobody".into(),
        })
        .await;
    let (reason, _) = owner
        .until("the refusal", PROMPT, |e| match e {
            ServerEvent::ChildObservationRejected {
                observer_id,
                reason,
                ..
            } if observer_id == "nobody" => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(reason.contains("@nobody"), "{reason}");

    // ListClients answers the asking connection with its own id.
    viewer
        .send(ClientRequest::ListClients {
            session_id: s.id.clone(),
        })
        .await;
    let ((clients, you), _) = viewer
        .until("ClientList", PROMPT, |e| match e {
            ServerEvent::ClientList { clients, you, .. } => Some((clients.clone(), *you)),
            _ => None,
        })
        .await;
    assert_eq!((clients.len(), you), (2, Some(viewer_id)));
    viewer
        .send(ClientRequest::ListClients {
            session_id: "no-such".into(),
        })
        .await;
    viewer
        .until("the refusal", PROMPT, |e| {
            matches!(e, ServerEvent::Error { .. }).then_some(())
        })
        .await;

    // The viewer leaves: the owner is told.
    detach(&mut viewer, &s.id).await;
    let (left, _) = owner
        .until("ClientDetached", PROMPT, |e| match e {
            ServerEvent::ClientDetached { client_id, .. } => Some(*client_id),
            _ => None,
        })
        .await;
    assert_eq!(left, viewer_id);

    // The child finishes: its view stays, and so does the client's focus on
    // it, until the client leaves the view.
    gate.notify_one();
    let _ = tokio::time::timeout(PROMPT, task).await;
    owner
        .until("the view's end", PROMPT, |e| match e {
            ServerEvent::ChildObservation {
                observer_id,
                ended: true,
                ..
            } if observer_id == "by-alias" => Some(()),
            _ => None,
        })
        .await;
    let focus_of_owner = |sessions: Vec<rb_ipc::LiveSession>| {
        sessions[0]
            .clients
            .iter()
            .find(|c| c.id == owner_id)
            .and_then(|c| c.focus.clone())
    };
    assert_eq!(
        focus_of_owner(live_sessions(&mut owner).await).as_deref(),
        Some(child.as_str())
    );
    owner
        .send(ClientRequest::UnwatchChild {
            observer_id: "by-alias".into(),
        })
        .await;
    assert_eq!(focus_of_owner(live_sessions(&mut owner).await), None);

    // A finished child's view is where the client looks too.
    owner
        .send(ClientRequest::WatchChild {
            observer_id: "after".into(),
            parent_session_id: s.id.clone(),
            child_session_id: child.clone(),
        })
        .await;
    owner
        .until("the finished child's view", PROMPT, |e| match e {
            ServerEvent::ChildObservation {
                observer_id,
                ended: true,
                ..
            } if observer_id == "after" => Some(()),
            _ => None,
        })
        .await;
    assert_eq!(
        focus_of_owner(live_sessions(&mut owner).await).as_deref(),
        Some(child.as_str())
    );
    owner
        .send(ClientRequest::UnwatchChild {
            observer_id: "after".into(),
        })
        .await;
    assert_eq!(focus_of_owner(live_sessions(&mut owner).await), None);
    // The last client leaves, so the session is closed and saved before the
    // test's directory goes.
    detach(&mut owner, &s.id).await;
}

/// A client detached by another hears who did it, and is detached as
/// `DetachSession` detaches it. The session stays while the one that asked
/// holds it, naming your own attachment is refused, and detaching the last
/// client of a session ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detaching_another_client_tells_it_who_and_follows_the_lifetime_rule() {
    let (s, _gate) = stalled_session().await;
    let mut tui = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    let (tui_id, _) = attach_as_client(&mut tui, &s.id).await;
    let mut other = Client::connect_as(&s.app, rb_ipc::ClientKind::Client);
    let (other_id, _) = attach_as_client(&mut other, &s.id).await;

    // Your own attachment is `DetachSession`'s.
    other
        .send(ClientRequest::DetachClient {
            session_id: s.id.clone(),
            client_id: other_id,
        })
        .await;
    let (message, _) = other
        .until("the refusal", PROMPT, |e| match e {
            ServerEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .await;
    assert!(message.contains("DetachSession"), "{message}");
    assert_eq!(client_list(&mut other, &s.id).await.len(), 2);

    // A client the session has not is refused.
    other
        .send(ClientRequest::DetachClient {
            session_id: s.id.clone(),
            client_id: 9_999_999,
        })
        .await;
    other
        .until("the refusal", PROMPT, |e| {
            matches!(e, ServerEvent::Error { .. }).then_some(())
        })
        .await;

    other
        .send(ClientRequest::DetachClient {
            session_id: s.id.clone(),
            client_id: tui_id,
        })
        .await;
    other
        .until("ClientDetached", PROMPT, |e| {
            matches!(e, ServerEvent::ClientDetached { client_id, .. } if *client_id == tui_id)
                .then_some(())
        })
        .await;
    let (by, _) = tui
        .until("Detached", PROMPT, |e| match e {
            ServerEvent::Detached { by, session_id } if *session_id == s.id => Some(by.clone()),
            _ => None,
        })
        .await;
    assert_eq!(
        (by.name.as_str(), by.kind),
        ("test", rb_ipc::ClientKind::Client)
    );
    assert!(
        s.app.get_bus(&s.id).await.is_some(),
        "the one that asked holds it"
    );
    let listed: Vec<_> = client_list(&mut other, &s.id)
        .await
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(listed, [other_id]);

    // The connection can attach again: what it kept of the old attachment
    // is no attachment.
    let (again, _) = attach_as_client(&mut tui, &s.id).await;
    assert_ne!(again, tui_id);

    // A client that only asks, holding nothing, detaches the last one:
    // the session ends with it.
    let mut cli = Client::connect(&s.app);
    detach(&mut other, &s.id).await;
    cli.send(ClientRequest::DetachClient {
        session_id: s.id.clone(),
        client_id: again,
    })
    .await;
    cli.until("ClientDetached", PROMPT, |e| {
        matches!(e, ServerEvent::ClientDetached { .. }).then_some(())
    })
    .await;
    assert!(s.app.get_bus(&s.id).await.is_none(), "the last client left");
}

/// A hold kept for a client that went away is a client in the list, and
/// `DetachClient` lets go of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_return_hold_is_listed_and_released_by_detaching_it() {
    let (s, _gate) = stalled_session().await;
    let mut away = connect_as_process(&s.app, OTHER_PROCESS);
    let (away_id, _) = attach_as_client(&mut away, &s.id).await;
    let mut viewer = Client::connect(&s.app);
    attach_as_client(&mut viewer, &s.id).await;

    // The connection is cut while its process lives.
    let held = s
        .app
        .hold_for_return(&s.id, away_id, None, Some(OTHER_PROCESS))
        .await
        .expect("a hold");
    let clients = client_list(&mut viewer, &s.id).await;
    let hold = clients
        .iter()
        .find(|c| c.id == held)
        .expect("the hold is listed");
    assert!(hold.return_hold && !hold.owns_input);
    assert_eq!(hold.pid, Some(OTHER_PROCESS));
    assert_eq!(hold.name, "test");
    assert_eq!(clients.len(), 2);

    viewer
        .send(ClientRequest::DetachClient {
            session_id: s.id.clone(),
            client_id: held,
        })
        .await;
    viewer
        .until("ClientDetached", PROMPT, |e| {
            matches!(e, ServerEvent::ClientDetached { client_id, .. } if *client_id == held)
                .then_some(())
        })
        .await;
    assert_eq!(client_list(&mut viewer, &s.id).await.len(), 1);
    assert!(s.app.get_bus(&s.id).await.is_some(), "the viewer holds it");
    gone_after_detach(viewer, &s.id).await;
    // What the cut client's connection teardown does later changes nothing.
    away.writer.shutdown().await.expect("close write half");
    gone(away).await;
}

async fn gone_after_detach(mut client: Client, session_id: &str) {
    detach(&mut client, session_id).await;
    client.writer.shutdown().await.expect("close write half");
    gone(client).await;
}

/// A child's id names its session's tree, and the daemon says which, so a
/// client that was given a child attaches to the session and opens the view.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_resolves_to_its_session_and_the_session_to_itself() {
    let (s, gate) = stalled_session().await;
    let mut owner = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    attach_as_client(&mut owner, &s.id).await;
    let (child, task) = live_child(&s, &mut owner).await;
    let resolve = |id: String| ClientRequest::ResolveSession { session_id: id };

    owner.send(resolve(child.clone())).await;
    let ((root, found), _) = owner
        .until("SessionResolved", PROMPT, |e| match e {
            ServerEvent::SessionResolved { root, child, .. } => Some((root.clone(), child.clone())),
            _ => None,
        })
        .await;
    assert_eq!(
        (root.as_str(), found.as_deref()),
        (s.id.as_str(), Some(child.as_str()))
    );

    owner.send(resolve(s.id.clone())).await;
    let ((root, found), _) = owner
        .until("SessionResolved", PROMPT, |e| match e {
            ServerEvent::SessionResolved { root, child, .. } => Some((root.clone(), child.clone())),
            _ => None,
        })
        .await;
    assert_eq!((root.as_str(), found), (s.id.as_str(), None));

    owner.send(resolve("gone".into())).await;
    owner
        .until("the refusal", PROMPT, |e| {
            matches!(e, ServerEvent::Error { .. }).then_some(())
        })
        .await;
    gate.notify_one();
    let _ = tokio::time::timeout(PROMPT, task).await;
    detach(&mut owner, &s.id).await;
}

/// What resuming lists is the top-level sessions: a child agent's saved
/// session is not offered, whatever it holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listing_sessions_leaves_out_the_child_agents_sessions() {
    use rb_agent::session::SessionRecord;
    let (s, _gate) = stalled_session().await;
    let mut lead = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/work/a");
    lead.messages
        .push(rb_ipc::TranscriptMessage::user_text("lead"));
    let mut child = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/work/a");
    child
        .messages
        .push(rb_ipc::TranscriptMessage::user_text("child"));
    child.parent_id = Some(lead.id.clone());
    for record in [&lead, &child] {
        s.app.store().save(record).await.unwrap();
    }
    let mut client = Client::connect(&s.app);
    client
        .send(ClientRequest::ListSessions {
            directory: Some("/work/a".into()),
            text: None,
            updated_from: None,
            updated_to: None,
        })
        .await;
    let (listed, _) = client
        .until("SessionList", PROMPT, |e| match e {
            ServerEvent::SessionList { sessions } => {
                Some(sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>())
            }
            _ => None,
        })
        .await;
    assert_eq!(listed, [lead.id]);
}

/// A connection that asked to close its session when it ends holds it, even
/// detached, so it is a client in the list. Another client can detach it: it
/// is told, the session stays with whoever holds it, and the connection's
/// end no longer closes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_for_closing_is_listed_and_released_by_detaching_it() {
    let (s, _gate) = stalled_session().await;
    let mut viewer = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    attach_as_client(&mut viewer, &s.id).await;
    let mut maker = Client::connect_as(&s.app, rb_ipc::ClientKind::Headless);
    maker
        .send(ClientRequest::CloseSessionOnDisconnect {
            session_id: s.id.clone(),
        })
        .await;
    // Its loop reads one request at a time: this one is settled when the
    // next is answered.
    maker.assert_loop_reads().await;

    let clients = client_list(&mut viewer, &s.id).await;
    let hold = clients
        .iter()
        .find(|c| c.owner_hold)
        .expect("the hold is a client");
    assert_eq!(
        (
            hold.kind,
            hold.name.as_str(),
            hold.owns_input,
            hold.return_hold
        ),
        (rb_ipc::ClientKind::Headless, "test", false, false)
    );
    let hold_id = hold.id;

    viewer
        .send(ClientRequest::DetachClient {
            session_id: s.id.clone(),
            client_id: hold_id,
        })
        .await;
    viewer
        .until("ClientDetached", PROMPT, |e| {
            matches!(e, ServerEvent::ClientDetached { client_id, .. } if *client_id == hold_id)
                .then_some(())
        })
        .await;
    maker
        .until("Detached", PROMPT, |e| {
            matches!(e, ServerEvent::Detached { .. }).then_some(())
        })
        .await;
    assert!(
        client_list(&mut viewer, &s.id)
            .await
            .iter()
            .all(|c| !c.owner_hold)
    );

    // The connection ends: the session it no longer holds stays.
    maker.writer.shutdown().await.expect("close write half");
    gone(maker).await;
    assert!(s.app.get_bus(&s.id).await.is_some(), "the viewer holds it");
    detach(&mut viewer, &s.id).await;
    assert!(s.app.get_bus(&s.id).await.is_none());
}

/// The client that owns the input leaves, and the other one that is attached
/// takes it over: it is told, and what only the owner may do works for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn when_the_owner_of_the_input_is_detached_the_next_client_takes_it() {
    let (s, _gate) = stalled_session().await;
    let mut owner = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    let (owner_id, _) = attach_as_client(&mut owner, &s.id).await;
    let mut next = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    let (next_id, _) = attach_as_client(&mut next, &s.id).await;
    let message = || ClientRequest::SendMessage {
        session_id: s.id.clone(),
        content: "answer me".into(),
        mentions: Vec::new(),
        images: Vec::new(),
    };

    next.send(message()).await;
    let (refusal, _) = next
        .until("the refusal", PROMPT, |e| match e {
            ServerEvent::Error { code, .. } => Some(*code),
            _ => None,
        })
        .await;
    assert_eq!(refusal, Some(rb_ipc::ErrorCode::NotOwner));

    let mut cli = Client::connect(&s.app);
    cli.send(ClientRequest::DetachClient {
        session_id: s.id.clone(),
        client_id: owner_id,
    })
    .await;
    let (new_owner, _) = next
        .until("InputOwnerChanged", PROMPT, |e| match e {
            ServerEvent::InputOwnerChanged { client_id, .. } => Some(*client_id),
            _ => None,
        })
        .await;
    assert_eq!(new_owner, next_id);
    assert!(
        client_list(&mut next, &s.id)
            .await
            .iter()
            .any(|c| c.id == next_id && c.owns_input)
    );

    next.send(message()).await;
    next.until("the message", PROMPT, |e| {
        matches!(e, ServerEvent::MessageAdded { .. }).then_some(())
    })
    .await;
    detach(&mut next, &s.id).await;
}

/// The input owner of a tree sends to a child agent in it as to any session:
/// the message waits behind the child's running turn. A client that only
/// watches the tree, and one that is not attached to it, are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_trees_input_owner_sends_to_a_child_and_no_one_else_does() {
    let (s, gate) = stalled_session().await;
    let mut owner = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    attach_as_client(&mut owner, &s.id).await;
    let (child, task) = live_child(&s, &mut owner).await;
    let submit = |id: &str| ClientRequest::SubmitInput {
        diagrams: None,
        session_id: child.clone(),
        content: "and then this".into(),
        mentions: Vec::new(),
        delivery: rb_ipc::Delivery::Queue,
        images: Vec::new(),
        client_msg_id: id.into(),
    };

    owner.send(submit("owner-1")).await;
    let (outcome, _) = owner
        .until("InputAdmitted", PROMPT, |e| match e {
            ServerEvent::InputAdmitted {
                session_id,
                outcome,
                ..
            } if *session_id == child => Some(*outcome),
            _ => None,
        })
        .await;
    assert_eq!(outcome, rb_ipc::Admission::Pending, "it waits for the turn");
    assert_eq!(s.app.queued_inputs(&child).len(), 1);

    let mut watcher = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    attach_as_client(&mut watcher, &s.id).await;
    let mut stranger = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    for (client, id) in [(&mut watcher, "watcher-1"), (&mut stranger, "stranger-1")] {
        client.send(submit(id)).await;
        client
            .until("InputRejected", PROMPT, |e| match e {
                ServerEvent::InputRejected { client_msg_id, .. } if client_msg_id == id => Some(()),
                _ => None,
            })
            .await;
    }
    assert_eq!(s.app.queued_inputs(&child).len(), 1, "only the owner's");

    gate.notify_one();
    detach(&mut watcher, &s.id).await;
    detach(&mut owner, &s.id).await;
    let _ = tokio::time::timeout(PROMPT, task).await;
}
