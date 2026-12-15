//! The plugin channel on a live engine (plugins A14): a plugin's daemon half
//! sends its UI half payloads, the engine keeps the latest and sends the set
//! to a client that comes later, and a UI request reaches the handler the
//! daemon half registered.

use super::*;
use rb_ipc::ServerMessage;
use serde_json::{Value, json};
use std::path::Path;

/// An engine with every bundled plugin but `git`. That plugin sends its
/// status from a task of the session, whenever git answers, and these tests
/// count the payloads a session holds and the pushes a client is sent.
fn engine() -> Arc<Engine> {
    let config = fake_config();
    let bundled = crate::testing::bundled_plugins()
        .into_iter()
        .filter(|plugin| plugin.dir_name != "git")
        .collect();
    Arc::new(
        Engine::builder(config.paths, config.settings)
            .bundled_plugins(bundled)
            .build()
            .expect("engine"),
    )
}

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A `todo` plugin: it sends its list when a session starts, and answers
/// `add` and `huge` requests.
fn todo_plugin() -> String {
    let dir = scratch_dir().join("todo");
    write(
        &dir,
        "plugin.json",
        &json!({ "name": "todo", "default_enabled": true }).to_string(),
    );
    write(
        &dir,
        "plugin/todo.lua",
        r#"
rb.on("session.start", function(ctx)
  rb.emit("items", { { text = "first", done = false } })
end)
rb.rpc.register("add", function(params, ctx)
  local items = rb.session.state.get("items") or {}
  items[#items + 1] = { text = params.text, done = false }
  rb.session.state.set("items", items)
  rb.emit("items", items)
  return { count = #items, client = ctx.client }
end)
rb.rpc.register("huge", function()
  rb.emit("items", { text = string.rep("x", 70000) })
end)
"#,
    );
    dir.to_string_lossy().into_owned()
}

async fn open(app: &Arc<Engine>, plugin_dir: String) -> (String, Vec<ServerEvent>) {
    let events = app
        .open_session_with(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            scratch_dir().to_string_lossy().into_owned(),
            OpenOptions {
                plugin_dirs: vec![plugin_dir],
                ..OpenOptions::default()
            },
        )
        .await
        .expect("open_session");
    let id = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened");
    // `session.start` is passive: its handlers run off the open path.
    app.get_runtime(&id)
        .await
        .expect("runtime")
        .hooks
        .settle()
        .await;
    (id, events)
}

fn plugin_events(events: &[ServerEvent]) -> Vec<(String, String, Value)> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::Plugin {
                plugin,
                name,
                payload,
                ..
            } => Some((plugin.clone(), name.clone(), payload.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payload_sent_at_session_start_is_kept_and_sent_to_a_client_that_comes_later() {
    let app = engine();
    let (id, _opened) = open(&app, todo_plugin()).await;
    let first = json!([{ "text": "first", "done": false }]);
    let expected = [("todo".to_string(), "items".to_string(), first)];
    assert_eq!(
        plugin_events(&app.plugin_payload_events(&id)),
        expected,
        "the engine holds what the plugin sent"
    );
    // A client that comes later is handed the same, without the plugin
    // sending anything again.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (late, _) = app.attach_writer(&id, tx).await.expect("attach");
    let mut sent = Vec::new();
    app.send_plugin_payloads(&id, &late, |event| sent.push(event));
    assert_eq!(plugin_events(&sent), expected);
}

/// The client is on the stream before the replay runs, and the reply that
/// lets it send a request goes out in between. A payload kept in that gap
/// reaches it live, and the replay must not send it a second time, nor put
/// the older value after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payload_kept_between_the_attach_and_the_replay_is_sent_once() {
    let app = engine();
    let (id, _) = open(&app, todo_plugin()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (handle, _) = app.attach_writer(&id, tx).await.expect("attach");

    app.plugin_request(
        Some(&id),
        "tui",
        "todo",
        "add",
        json!({ "text": "second" }),
        None,
    )
    .await
    .expect("answer");

    let mut replayed = Vec::new();
    app.send_plugin_payloads(&id, &handle, |event| replayed.push(event));
    assert!(
        replayed.is_empty(),
        "sent again: {:?}",
        plugin_events(&replayed)
    );
    let live = rx.try_recv().expect("the live payload");
    assert!(matches!(
        &*live,
        ServerMessage::Push {
            event: ServerEvent::Plugin { .. }
        }
    ));
    assert!(rx.try_recv().is_err(), "one live payload only");

    // An open reply queued only now clears the client's earlier push.
    // It must be followed by the current payload, even though that value
    // was not in the cache at attachment.
    app.reply_with_plugin_payloads(&id, handle, || (), |event| replayed.push(event));
    assert_eq!(
        plugin_events(&replayed),
        plugin_events(&app.plugin_payload_events(&id))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_runs_the_handler_and_its_payload_reaches_an_attached_client() {
    let app = engine();
    let (id, _) = open(&app, todo_plugin()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.attach_writer(&id, tx).await.expect("attach");

    let answer = app
        .plugin_request(
            Some(&id),
            "tui",
            "todo",
            "add",
            json!({ "text": "second" }),
            None,
        )
        .await
        .expect("answer");
    assert_eq!(answer, json!({ "count": 1, "client": "tui" }));

    let message = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("an event")
        .expect("open channel");
    // A payload is a push, not an event of the stream: the cache already
    // gives a client that comes later the latest, so it needs no seq and no
    // slot in the ring a resuming client reads.
    let ServerMessage::Push {
        event:
            ServerEvent::Plugin {
                session_id,
                plugin,
                name,
                payload,
            },
    } = &*message
    else {
        panic!("expected a pushed plugin event, got {message:?}");
    };
    assert_eq!(session_id.as_deref(), Some(id.as_str()));
    assert_eq!((plugin.as_str(), name.as_str()), ("todo", "items"));
    assert_eq!(payload, &json!([{ "text": "second", "done": false }]));

    // The cache holds the latest, not the history.
    assert_eq!(
        plugin_events(&app.plugin_payload_events(&id)),
        [(
            "todo".to_string(),
            "items".to_string(),
            json!([{ "text": "second", "done": false }])
        )]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oversized_payload_is_refused_with_the_limit_and_the_old_one_stands() {
    let app = engine();
    let (id, _) = open(&app, todo_plugin()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.attach_writer(&id, tx).await.expect("attach");

    let error = app
        .plugin_request(Some(&id), "tui", "todo", "huge", Value::Null, None)
        .await
        .unwrap_err();
    assert!(error.contains("rb.emit"), "{error}");
    assert!(error.contains("over the limit of 65536"), "{error}");
    assert!(
        rx.try_recv().is_err(),
        "a refused payload is sent to no one"
    );
    assert_eq!(
        plugin_events(&app.plugin_payload_events(&id))[0].2,
        json!([{ "text": "first", "done": false }])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_cannot_be_answered_says_why() {
    let app = engine();
    let (id, _) = open(&app, todo_plugin()).await;
    let missing = app
        .plugin_request(Some(&id), "tui", "todo", "nope", Value::Null, None)
        .await
        .unwrap_err();
    assert_eq!(missing, "todo has no rpc method \"nope\"");
    let closed = app
        .plugin_request(Some("no-such"), "tui", "todo", "add", Value::Null, None)
        .await
        .unwrap_err();
    assert_eq!(closed, "no live session: no-such");
    let daemon = app
        .plugin_request(None, "tui", "todo", "add", Value::Null, None)
        .await
        .unwrap_err();
    assert!(daemon.contains("needs a session"), "{daemon}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_the_session_lets_go_of_its_payloads() {
    let app = engine();
    let (id, _) = open(&app, todo_plugin()).await;
    assert_eq!(app.plugin_payload_events(&id).len(), 1);
    app.close_session(&id).await.expect("close");
    assert!(app.plugin_payload_events(&id).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payload_for_a_session_that_is_gone_is_dropped_and_keeps_nothing() {
    let app = engine();
    let (id, _) = open(&app, todo_plugin()).await;
    app.close_session(&id).await.expect("close");
    // A handler that runs as the session closes may still emit.
    app.emit_plugin_payload(&id, "todo", "items", json!([1]))
        .expect("no error for a session that closed");
    assert!(app.plugin_payload_events(&id).is_empty());
}

/// Regression: a payload kept while the map of buses was locked had its send
/// handed to a task, and a later payload that found the bus free went out
/// first, so clients ended on the older one.
#[tokio::test(flavor = "current_thread")]
async fn payloads_kept_while_the_buses_are_locked_still_go_out_in_order() {
    let app = engine();
    let id = "locked";
    let bus = Arc::new(SessionBus::new(id));
    app.insert_bus_for_test(id, bus.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let _handle = bus.attach(tx);

    let registry = app.sessions.clone();
    let write = registry.hold_buses().await;
    app.emit_plugin_payload(id, "todo", "items", json!(1))
        .expect("kept");
    app.emit_plugin_payload(id, "todo", "items", json!(2))
        .expect("kept");
    drop(write);
    // The lock is free before the task for the first two ran.
    app.emit_plugin_payload(id, "todo", "items", json!(3))
        .expect("kept");
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    let mut seen = Vec::new();
    while let Ok(message) = rx.try_recv() {
        if let ServerMessage::Push {
            event: ServerEvent::Plugin { payload, .. },
        } = &*message
        {
            seen.push(payload.clone());
        }
    }
    assert_eq!(seen, [json!(1), json!(2), json!(3)]);
    assert_eq!(
        plugin_events(&app.plugin_payload_events(id))[0].2,
        json!(3),
        "the cache holds what the clients ended on"
    );
}

/// Regression: each payload took a seq and a slot of the replay ring, so a
/// plugin that emits often pushed the events a resuming client needs out of
/// it.
#[tokio::test(flavor = "current_thread")]
async fn payloads_take_no_place_in_the_stream() {
    let app = engine();
    let id = "quiet";
    let bus = Arc::new(SessionBus::new(id));
    app.insert_bus_for_test(id, bus.clone()).await;
    let before = bus.last_seq();
    for n in 0..5000 {
        app.emit_plugin_payload(id, "git", "status", json!(n))
            .expect("kept");
    }
    assert_eq!(bus.last_seq(), before);
}
