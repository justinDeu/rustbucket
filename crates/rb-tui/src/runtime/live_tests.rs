//! The session tree and its clients in the UI's Lua: `rb.ui.session.tree`
//! kept from events, `focus` that never leaves, `attach` that is guarded as a
//! resume is, and the exit of a client another one detached.

use super::tests::{
    TEST_BUILD, knows_a_model, last_notice, make_runtime_with_client, session_status,
};
use super::*;
use rb_client::link::{MemoryDaemon, memory_link};
use rb_ipc::{AgentRunStatus, ClientInfo, ClientKind, ClientRef};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn eval(runtime: &TuiRuntime, source: &str) -> serde_json::Value {
    runtime.lua.eval_json(source).expect(source)
}

fn run(runtime: &TuiRuntime, source: &str) {
    runtime
        .lua
        .raw()
        .load(source)
        .exec()
        .unwrap_or_else(|e| panic!("{source}: {e}"));
}

fn fails(runtime: &TuiRuntime, source: &str) -> String {
    runtime
        .lua
        .raw()
        .load(source)
        .exec()
        .expect_err(source)
        .to_string()
}

fn client(id: u64, name: &str, focus: Option<&str>) -> ClientInfo {
    ClientInfo {
        id,
        kind: ClientKind::Tui,
        name: name.to_string(),
        pid: Some(4000 + id as i32),
        instance: None,
        attached_at: 100,
        owns_input: id == 1,
        focus: focus.map(str::to_string),
        return_hold: false,
        owner_hold: false,
    }
}

fn run_info(id: &str, parent: &str, alias: &str, status: AgentRunStatus) -> rb_ipc::RunInfo {
    serde_json::from_value(json!({
        "run_id": id,
        "parent_session_id": parent,
        "agent": "explore",
        "status": status,
        "message": null,
        "alias": alias,
    }))
    .unwrap()
}

/// The roster the tests share: `@scout` with `@digger` below it, and
/// `@writer`, in session `s-1`.
fn roster() -> ServerEvent {
    ServerEvent::RunList {
        runs: vec![
            run_info("c-1", "s-1", "scout", AgentRunStatus::Running),
            run_info("g-1", "c-1", "digger", AgentRunStatus::Succeeded),
            run_info("c-2", "s-1", "writer", AgentRunStatus::Running),
        ],
    }
}

async fn hears(runtime: &mut TuiRuntime, events: Vec<ServerEvent>) {
    for event in events {
        runtime.handle_server_event(event).await.unwrap();
    }
    runtime.before_lua();
}

/// What the tree of the UI's Lua holds is what the daemon's events said,
/// with no request, and a script that listens hears the same events.
#[tokio::test]
async fn the_tree_stays_current_from_events() {
    let (link, _daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    run(
        &runtime,
        r#"
        heard = {}
        rb.ui.on("server.event", function(ctx) heard[#heard + 1] = ctx.type end, {
          types = { "ClientList", "ClientAttached", "ClientFocused", "ClientDetached",
                    "SessionLive", "SessionEnded", "LiveSessions", "Detached" } })
        "#,
    );
    hears(
        &mut runtime,
        vec![
            ServerEvent::ClientList {
                session_id: "s-1".into(),
                clients: vec![client(1, "me", None)],
                you: Some(1),
            },
            roster(),
        ],
    )
    .await;
    let tree = eval(&runtime, "return rb.ui.session.tree()");
    assert_eq!(tree["session_id"], "s-1");
    assert_eq!(tree["you"], 1);
    assert_eq!(tree["clients"][0]["self"], true);
    assert_eq!(tree["clients"][0]["name"], "me");
    assert_eq!(tree["children"][0]["alias"], "scout");
    assert_eq!(tree["children"][0]["status"], "running");
    assert_eq!(tree["children"][0]["children"][0]["alias"], "digger");
    assert_eq!(tree["children"][0]["children"][0]["depth"], 1);
    assert_eq!(tree["children"][1]["alias"], "writer");

    // Another client joins and looks at the grandchild.
    hears(
        &mut runtime,
        vec![
            ServerEvent::ClientAttached {
                session_id: "s-1".into(),
                client: client(2, "viewer", None),
            },
            ServerEvent::ClientFocused {
                session_id: "s-1".into(),
                client_id: 2,
                focus: Some("g-1".into()),
            },
        ],
    )
    .await;
    let clients = eval(&runtime, "return rb.ui.session.clients()");
    assert_eq!(clients.as_array().unwrap().len(), 2);
    assert_eq!(clients[1]["focus"], "g-1");
    assert_eq!(clients[1]["focus_path"], "@scout/digger");
    assert_eq!(clients[1]["self"], false);

    hears(
        &mut runtime,
        vec![
            ServerEvent::ClientDetached {
                session_id: "s-1".into(),
                client_id: 2,
            },
            ServerEvent::SessionLive {
                session_id: "s-2".into(),
            },
            ServerEvent::SessionEnded {
                session_id: "s-2".into(),
            },
        ],
    )
    .await;
    let clients = eval(&runtime, "return rb.ui.session.clients()");
    assert_eq!(clients.as_array().unwrap().len(), 1);
    assert_eq!(
        eval(&runtime, "return heard"),
        json!([
            "ClientList",
            "ClientAttached",
            "ClientFocused",
            "ClientDetached",
            "SessionLive",
            "SessionEnded"
        ])
    );

    // The client's own focus is what its view shows.
    assert_eq!(
        eval(&runtime, "return rb.ui.session.current()"),
        json!({ "session_id": "s-1" })
    );
    runtime
        .snapshot
        .begin_observation("o-1".into(), "g-1".into());
    runtime.before_lua();
    assert_eq!(
        eval(&runtime, "return rb.ui.session.current()"),
        json!({
            "session_id": "s-1",
            "focus": "g-1",
            "focus_alias": "digger",
            "focus_path": "@scout/digger",
        })
    );
}

/// A daemon that records every request, answers a status with `status`, and
/// a `ResolveSession` and an `AttachSession` as a daemon with the session
/// `s-2` (and its child `c-9`) live would.
fn scripted(mut daemon: MemoryDaemon, status: ServerEvent) -> Arc<Mutex<Vec<ClientRequest>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        while let Some((id, request)) = daemon.next_request().await {
            record.lock().unwrap().push(request.clone());
            match request {
                ClientRequest::GetSessionStatus { .. } => daemon.reply(id, vec![status.clone()]),
                ClientRequest::ResolveSession { session_id } => {
                    let child = (session_id == "c-9").then(|| session_id.clone());
                    let root = if child.is_some() { "s-2" } else { &session_id };
                    daemon.reply(
                        id,
                        vec![ServerEvent::SessionResolved {
                            root: root.to_string(),
                            session_id,
                            child,
                        }],
                    );
                }
                ClientRequest::AttachSession { session_id } => {
                    if session_id == "s-noisy" {
                        // The session on show goes on while the attach waits.
                        daemon.push(ServerEvent::Error {
                            message: "the old session's turn failed".into(),
                            code: None,
                        });
                        daemon.push(ServerEvent::Detached {
                            session_id: "s-1".into(),
                            by: ClientRef {
                                kind: ClientKind::Client,
                                name: "rustbucket-cli".into(),
                                pid: Some(7),
                            },
                        });
                    }
                    daemon.reply(
                        id,
                        vec![
                            ServerEvent::AttachAccepted {
                                earlier: 0,
                                permission_mode: None,
                                mode_stamp: None,
                                session_id: session_id.clone(),
                                transcript: Vec::new(),
                                is_input_owner: false,
                                provider: None,
                                model: None,
                                reasoning_effort: None,
                                plugins: None,
                                project: None,
                            },
                            ServerEvent::ClientList {
                                session_id,
                                clients: vec![client(5, "other", None), client(6, "me", None)],
                                you: Some(6),
                            },
                        ],
                    );
                }
                _ => daemon.reply(id, Vec::new()),
            }
        }
    });
    seen
}

/// What the daemon has been sent: it reads its requests on a task of its
/// own, which a yield lets run.
async fn requests(seen: &Mutex<Vec<ClientRequest>>) -> Vec<ClientRequest> {
    tokio::task::yield_now().await;
    seen.lock().unwrap().clone()
}

/// Opening a child's view is a view inside the attachment: it asks the
/// daemon nothing about leaving, even when leaving would be refused, and an
/// address that names no child is an error.
#[tokio::test]
async fn focus_opens_and_closes_a_childs_view_and_is_never_guarded() {
    let (link, daemon) = memory_link(TEST_BUILD);
    // This client alone holds a session whose turn runs: a switch would be
    // refused.
    let seen = scripted(daemon, session_status("s-1", 1, true, Default::default()));
    let mut runtime = make_runtime_with_client(link);
    hears(&mut runtime, vec![roster()]).await;

    run(&runtime, r#"rb.ui.session.focus("@scout/digger")"#);
    runtime.pump_ui_effects().await.unwrap();
    let watching = runtime
        .snapshot
        .observation
        .as_ref()
        .expect("a view opened");
    assert_eq!(watching.child_session_id, "g-1");
    assert!(requests(&seen).await.iter().any(|r| matches!(
        r,
        ClientRequest::WatchChild { parent_session_id, child_session_id, .. }
            if parent_session_id == "s-1" && child_session_id == "g-1"
    )));

    // By id, from a view already open: the first closes and the next opens.
    run(&runtime, r#"rb.ui.session.focus("c-2")"#);
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime
            .snapshot
            .observation
            .as_ref()
            .unwrap()
            .child_session_id,
        "c-2"
    );
    assert!(
        requests(&seen)
            .await
            .iter()
            .any(|r| matches!(r, ClientRequest::UnwatchChild { .. }))
    );

    run(&runtime, "rb.ui.session.focus(nil)");
    runtime.pump_ui_effects().await.unwrap();
    assert!(runtime.snapshot.observation.is_none());

    assert!(
        fails(&runtime, r#"rb.ui.session.focus("@nobody")"#).contains("@nobody"),
        "an address that names no child is an error"
    );
    let all = requests(&seen).await;
    assert!(
        !all.iter().any(|r| matches!(
            r,
            ClientRequest::GetSessionStatus { .. }
                | ClientRequest::DetachSession { .. }
                | ClientRequest::AttachSession { .. }
        )),
        "a view leaves nothing: {all:?}"
    );
    assert!(runtime.leave.pending.is_none());
}

/// Attaching to another tree leaves the session on show, so it waits on what
/// leaving ends as a resume does: a turn refuses it, work asks first, and
/// when nothing is lost the client attaches and the old session detaches.
#[tokio::test]
async fn attach_is_guarded_like_a_resume() {
    let agents = rb_ipc::SessionWork {
        agents: 2,
        ..Default::default()
    };
    // (status of the session on show, attaches at once, is asked, refused)
    let cases = [
        (
            session_status("s-1", 1, false, Default::default()),
            true,
            false,
            false,
        ),
        (session_status("s-1", 2, true, agents), true, false, false),
        (
            session_status("s-1", 1, true, Default::default()),
            false,
            false,
            true,
        ),
        (session_status("s-1", 1, false, agents), false, true, false),
    ];
    for (status, goes, asked, refused) in cases {
        let (link, daemon) = memory_link(TEST_BUILD);
        let seen = scripted(daemon, status.clone());
        let mut runtime = make_runtime_with_client(link);
        knows_a_model(&mut runtime);
        run(&runtime, r#"rb.ui.session.attach("s-2")"#);
        runtime.pump_ui_effects().await.unwrap();
        let case = format!("{status:?}");
        let attached = requests(&seen).await.iter().any(
            |r| matches!(r, ClientRequest::AttachSession { session_id } if session_id == "s-2"),
        );
        assert_eq!(attached, goes, "{case}");
        assert_eq!(runtime.leave.pending.is_some(), asked, "{case}");
        assert_eq!(
            last_notice(&runtime).contains("A turn is running"),
            refused,
            "{case}"
        );
        if goes {
            assert_eq!(
                runtime.snapshot.session_id.as_deref(),
                Some("s-2"),
                "{case}"
            );
            tokio::task::yield_now().await;
            assert!(
                requests(&seen).await.iter().any(|r| matches!(
                    r,
                    ClientRequest::DetachSession { session_id } if session_id == "s-1"
                )),
                "the old session detached: {case}"
            );
        } else {
            assert_eq!(
                runtime.snapshot.session_id.as_deref(),
                Some("s-1"),
                "{case}"
            );
        }
        if asked {
            // A yes goes where the switch was going.
            runtime.leave_confirmed().await.unwrap();
            assert_eq!(
                runtime.snapshot.session_id.as_deref(),
                Some("s-2"),
                "{case}"
            );
        }
    }
}

/// A child's id attaches to the child's session and opens the child's view.
/// A child of the tree on show is only a view.
#[tokio::test]
async fn attaching_to_a_child_opens_its_tree_with_the_view_on_it() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let seen = scripted(daemon, session_status("s-1", 1, false, Default::default()));
    let mut runtime = make_runtime_with_client(link);
    hears(&mut runtime, vec![roster()]).await;

    // In the tree on show: a view, nothing asked of the daemon but the watch.
    run(&runtime, r#"rb.ui.session.attach("c-2")"#);
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    assert_eq!(
        runtime
            .snapshot
            .observation
            .as_ref()
            .unwrap()
            .child_session_id,
        "c-2"
    );
    assert!(!requests(&seen).await.iter().any(|r| matches!(
        r,
        ClientRequest::AttachSession { .. } | ClientRequest::ResolveSession { .. }
    )));

    // Elsewhere: attach to its session, then watch it there.
    run(&runtime, r#"rb.ui.session.attach("c-9")"#);
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-2"));
    let watching = runtime
        .snapshot
        .observation
        .as_ref()
        .expect("the child's view");
    assert_eq!(
        (
            watching.parent_session_id.as_str(),
            watching.child_session_id.as_str()
        ),
        ("s-2", "c-9")
    );
    let all = requests(&seen).await;
    assert!(all.iter().any(|r| matches!(
        r,
        ClientRequest::WatchChild { parent_session_id, child_session_id, .. }
            if parent_session_id == "s-2" && child_session_id == "c-9"
    )));
    // The tree of the new session starts from what the daemon answered, which
    // the loop reads next.
    while let Some(event) = runtime.client.try_next_event().await {
        runtime.handle_server_event(event).await.unwrap();
    }
    runtime.before_lua();
    let tree = eval(&runtime, "return rb.ui.session.tree()");
    assert_eq!(tree["session_id"], "s-2");
    assert_eq!(tree["you"], 6);
}

/// `rustbucket attach` was given a child: it is attached to the child's
/// session, and the child's view opens once the attach is accepted.
#[tokio::test]
async fn an_attach_given_a_child_opens_the_view_when_accepted() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let _seen = scripted(daemon, session_status("s-1", 1, false, Default::default()));
    let mut runtime = make_runtime_with_client(link);
    let (root, focus) =
        super::lifecycle::resolve_attach_target(runtime.client.as_ref(), "c-9".into()).await;
    assert_eq!((root.as_str(), focus.as_deref()), ("s-2", Some("c-9")));
    // A session is its own tree, and an id the daemon cannot place is
    // attached as it came.
    let (root, focus) =
        super::lifecycle::resolve_attach_target(runtime.client.as_ref(), "s-3".into()).await;
    assert_eq!((root.as_str(), focus), ("s-3", None));

    runtime.status.attach_focus = Some("c-9".into());
    runtime.initialize_attach("s-2".into(), None).await.unwrap();
    runtime
        .handle_server_event(ServerEvent::Subscribed {
            earlier: 0,
            permission_mode: None,
            mode_stamp: None,
            session_id: "s-2".into(),
            is_input_owner: false,
            provider: None,
            model: None,
            reasoning_effort: None,
            replayed: false,
            transcript: Vec::new(),
            last_seq: 0,
            plugins: None,
            project: None,
        })
        .await
        .unwrap();
    let watching = runtime.snapshot.observation.as_ref().expect("the view");
    assert_eq!(watching.child_session_id, "c-9");
    assert!(runtime.status.attach_focus.is_none());
}

/// Another client detached this one: the loop ends, and what it prints
/// afterwards names who did it. A detach of another session changes nothing.
#[tokio::test]
async fn being_detached_ends_the_loop_and_names_who_did_it() {
    let (link, _daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    let by = ClientRef {
        kind: ClientKind::Client,
        name: "rustbucket-cli".into(),
        pid: Some(99),
    };
    runtime
        .handle_server_event(ServerEvent::Detached {
            session_id: "s-other".into(),
            by: by.clone(),
        })
        .await
        .unwrap();
    assert!(runtime.status.detached.is_none());
    assert_eq!(
        runtime.pump_ui_effects().await.unwrap().control,
        LoopControl::Continue
    );

    runtime
        .handle_server_event(ServerEvent::Detached {
            session_id: "s-1".into(),
            by,
        })
        .await
        .unwrap();
    assert_eq!(
        runtime.pump_ui_effects().await.unwrap().control,
        LoopControl::Exit
    );
    assert_eq!(
        runtime
            .status
            .detached
            .as_ref()
            .map(|(_, line)| line.as_str()),
        Some("rustbucket: detached from session s-1 by rustbucket-cli (pid 99)")
    );
}

/// Other events the daemon sends while an attach waits for its answer are not
/// that answer: an error of the session on show is no refusal, the switch
/// goes through, the old session is let go of, and a detach of this client
/// is not lost.
#[tokio::test]
async fn an_attach_waits_for_its_own_answer_and_keeps_what_comes_meanwhile() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let seen = scripted(daemon, session_status("s-1", 1, false, Default::default()));
    let mut runtime = make_runtime_with_client(link);
    knows_a_model(&mut runtime);

    run(&runtime, r#"rb.ui.session.attach("s-noisy")"#);
    runtime.pump_ui_effects().await.unwrap();
    // What the daemon sent that the wait did not read, the loop reads next.
    while let Some(event) = runtime.client.try_next_event().await {
        runtime.handle_server_event(event).await.unwrap();
    }
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-noisy"));
    assert!(
        requests(&seen).await.iter().any(|r| matches!(
            r,
            ClientRequest::DetachSession { session_id } if session_id == "s-1"
        )),
        "the old session was let go of"
    );
    assert!(
        runtime.status.detached.is_none(),
        "detached from the session left, not from the one on show"
    );
}
