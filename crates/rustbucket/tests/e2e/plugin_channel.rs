//! The plugin channel through the real binary: a plugin's daemon half sends
//! its UI half payloads and answers its requests, and a client that attaches
//! later is sent what the plugin sent before it came.

use crate::harness::{CHILD_LIMIT, Env, Holder, Script};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const QUIET: Duration = Duration::from_millis(300);

/// A `todo` plugin of one session: it sends its list when the session
/// starts and `done` when a turn ends, answers `add` by sending the longer list, and `huge` by sending
/// more than a payload may hold.
fn todo_plugin(parent: &Path) -> PathBuf {
    let dir = parent.join("todo");
    std::fs::create_dir_all(dir.join("plugin")).expect("plugin dir");
    std::fs::write(
        dir.join("plugin.json"),
        json!({ "name": "todo", "version": "1.0.0", "default_enabled": true }).to_string(),
    )
    .expect("manifest");
    std::fs::write(
        dir.join("plugin/todo.lua"),
        r#"
local items = { { text = "first", done = false } }

rb.on("session.start", function(ctx)
  rb.emit("items", items)
end)

rb.on("turn.complete", function(ctx)
  rb.emit("done", true)
end)

rb.rpc.register("add", function(params, ctx)
  items[#items + 1] = { text = params.text, done = false }
  rb.emit("items", items)
  return { count = #items, client = ctx.client, session = rb.session.id() }
end)

rb.rpc.register("huge", function()
  rb.emit("items", { text = string.rep("x", 70000) })
end)
"#,
    )
    .expect("plugin script");
    dir
}

fn request(session: &Value, id: u64, method: &str, params: Value) -> Value {
    json!({ "PluginRequest": {
        "session_id": session,
        "plugin": "todo",
        "method": method,
        "params": params,
        "id": id,
    }})
}

/// Read until the reply to a request: the reply, and the events that came
/// before it.
async fn reply_of(holder: &mut Holder) -> (Value, Vec<(String, Value)>) {
    let mut before = Vec::new();
    loop {
        let (name, body) = holder.next(CHILD_LIMIT).await.expect("a reply arrives");
        if name == "PluginReply" {
            return (body, before);
        }
        before.push((name, body));
    }
}

/// The `Plugin` events among `events`, as (plugin, name, payload).
/// The plugin payloads among `events`, leaving out the bundled `git`
/// plugin's status, which every session sends.
fn payloads(events: &[(String, Value)]) -> Vec<(String, String, Value)> {
    events
        .iter()
        .filter(|(name, body)| name == "Plugin" && body["plugin"] != "git")
        .map(|(_, body)| {
            (
                body["plugin"].as_str().unwrap().to_string(),
                body["name"].as_str().unwrap().to_string(),
                body["payload"].clone(),
            )
        })
        .collect()
}

/// Read until the `todo` plugin's start payload has arrived, taking the
/// quiet window's tail with it, and return everything that was read. The
/// payload is the gate, not the window: the start hook runs after the open
/// reply, and under load it can land past any quiet window — a plain
/// `drain(QUIET)` then read as "the payload never came", or swallowed it
/// into a later assertion.
///
/// The payload can also land BEFORE the open reply: the daemon puts the
/// client on the session's stream before it answers the open, and the start
/// hook's `rb.emit` can land in that gap, so the payload arrives on the
/// stream while [`Holder::until`] is still waiting for `SessionOpened`. A
/// client that answers a request still receives what the stream pushed
/// meanwhile, so the skipped events are checked first — reading the socket
/// again would wait for a second payload the daemon will not send (it keeps
/// the latest per name and sends it once).
///
/// A payload that never comes is a loss somewhere between the start hook and
/// this socket, so the timeout says what the client did read and what the
/// daemon logged, instead of one bare line.
async fn until_start_payload(env: &Env, holder: &mut Holder) -> Vec<(String, Value)> {
    let is_start_payload = |(name, body): &(String, Value)| {
        name == "Plugin" && body["plugin"] == "todo" && body["name"] == "items"
    };
    let mut events = holder.take_skipped();
    if events.iter().any(is_start_payload) {
        events.extend(holder.drain(QUIET).await);
        return events;
    }
    loop {
        let Some(event) = holder.next(CHILD_LIMIT).await else {
            panic!(
                "the plugin's start payload did not arrive in {CHILD_LIMIT:?}. \
                 The client read: {events:?}. Daemon log tail:\n{}",
                daemon_log_tail(env).await,
            );
        };
        let arrived = is_start_payload(&event);
        events.push(event);
        if arrived {
            events.extend(holder.drain(QUIET).await);
            return events;
        }
    }
}

/// The last lines the daemon of `env` wrote to its log, for a failure that
/// needs its side of the story.
async fn daemon_log_tail(env: &Env) -> String {
    const TAIL: usize = 60;
    let path = env.daemon_paths().log_path;
    let shown = path.display().to_string();
    let read = tokio::task::spawn_blocking(move || std::fs::read_to_string(path).ok())
        .await
        .ok()
        .flatten();
    let log = read.unwrap_or_else(|| format!("(no log at {shown})"));
    let start = log.lines().count().saturating_sub(TAIL);
    log.lines().skip(start).collect::<Vec<_>>().join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_reaches_the_handler_and_a_client_that_attaches_later_sees_the_payload() {
    let env = Env::new(Script::new()).await;
    let dir = todo_plugin(env.root());
    let _daemon = env.serve().await;
    let (mut owner, id) = Holder::open_with(
        &env,
        None,
        json!({ "plugin_dirs": [dir.to_string_lossy()] }),
    )
    .await;
    let session = json!(id);
    // What the plugin sent at start came with the open.
    assert!(!payloads(&until_start_payload(&env, &mut owner).await).is_empty());

    owner
        .send(request(
            &session,
            11,
            "add",
            json!({ "text": "write tests" }),
        ))
        .await;
    let (reply, live) = reply_of(&mut owner).await;
    assert_eq!(reply["id"], 11);
    assert_eq!(reply["plugin"], "todo");
    assert_eq!(reply["method"], "add");
    assert_eq!(
        reply["result"],
        json!({ "count": 2, "client": "e2e", "session": id })
    );
    assert!(reply.get("error").is_none(), "{reply}");

    // The owner heard the payload on the session's stream, before the
    // handler returned.
    let both = json!([
        { "text": "first", "done": false },
        { "text": "write tests", "done": false }
    ]);
    assert_eq!(
        payloads(&live),
        [("todo".to_string(), "items".to_string(), both.clone())]
    );

    // A client that attaches now gets it with the attach, with nothing sent
    // again.
    let mut late = Holder::connect(&env).await;
    late.send(json!({ "AttachSession": { "session_id": id } }))
        .await;
    late.until("AttachAccepted").await;
    let after = late.drain(QUIET).await;
    assert_eq!(
        payloads(&after),
        [("todo".to_string(), "items".to_string(), both)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_payload_a_plugin_sent_at_start_is_there_when_a_client_opens_the_session() {
    let env = Env::new(Script::new()).await;
    let dir = todo_plugin(env.root());
    let _daemon = env.serve().await;
    let (mut owner, _id) = Holder::open_with(
        &env,
        None,
        json!({ "plugin_dirs": [dir.to_string_lossy()] }),
    )
    .await;
    // `SessionOpened` was read. The payload follows it: from the stream when
    // the handler ran after the client was on it, and from the set the daemon
    // sends once it has answered, which can both hold it. The payload gates
    // the read: a quiet window only says nothing came inside it.
    let events = until_start_payload(&env, &mut owner).await;
    let first = (
        "todo".to_string(),
        "items".to_string(),
        json!([{ "text": "first", "done": false }]),
    );
    let got = payloads(&events);
    assert!(!got.is_empty(), "{events:?}");
    assert!(got.iter().all(|payload| *payload == first), "{got:?}");
}

/// The daemon puts the client that opened a session on its stream before it
/// answers the open, so the start hook's payload can reach the client ahead
/// of the `SessionOpened` reply. A client that waits for a reply still owns
/// what the stream pushed meanwhile: reading for the payload after the open
/// must find the one that arrived before the reply, not wait for a second
/// copy the daemon will not send. Deterministic, against a scripted daemon
/// that answers the open with the payload already on the wire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payload_that_arrives_before_the_open_reply_is_still_read() {
    use rb_ipc::ServerEvent;
    use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
    use rb_schema::usage::Usage;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let env = Env::new(Script::new()).await;
    let scratch = rb_testing::TestDir::new();
    let socket = scratch.socket("scripted.sock");
    let listener = tokio::net::UnixListener::bind(&socket).expect("bind the scripted daemon");
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("a client");
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let mut line = String::new();
        read.read_line(&mut line).await.expect("the hello");
        write
            .write_all(br#"{"kind":"welcome","protocol":4}"#)
            .await
            .unwrap();
        write.write_all(b"\n").await.unwrap();
        line.clear();
        read.read_line(&mut line).await.expect("the open");
        // The payload lands on the stream before the reply does.
        let payload = serde_json::to_value(ServerEvent::Plugin {
            session_id: Some("s1".to_string()),
            plugin: "todo".to_string(),
            name: "items".to_string(),
            payload: json!([{ "text": "first", "done": false }]),
        })
        .unwrap();
        let reply = serde_json::to_value(ServerEvent::SessionOpened {
            session_id: "s1".to_string(),
            messages: vec![TranscriptMessage {
                id: "m1".to_string(),
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "hello".to_string(),
                }],
                created_at: 0,
            }],
            earlier: 0,
            permission_mode: "regular".to_string(),
            mode_stamp: None,
            usage_total: Usage::default(),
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
        })
        .unwrap();
        for message in [
            json!({ "kind": "push", "event": payload }),
            json!({ "kind": "reply", "id": 1, "events": [reply] }),
        ] {
            write
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
        }
        // Hold the connection open, the way the daemon does: the client that
        // lost the payload waits for it, and only the test's limit ends it.
        loop {
            line.clear();
            if read.read_line(&mut line).await.unwrap_or_default() == 0 {
                break;
            }
        }
    });

    let mut owner = Holder::connect_socket(&socket, None).await;
    owner
        .send(json!({ "OpenSession": {
            "provider": "fake",
            "model": "fake-1",
            "cwd": env.work_dir,
        } }))
        .await;
    // The reply is read after the payload line; the payload must survive it.
    owner.until("SessionOpened").await;
    let first = json!([{ "text": "first", "done": false }]);
    assert_eq!(
        payloads(&until_start_payload(&env, &mut owner).await),
        [("todo".to_string(), "items".to_string(), first)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payload_over_the_cap_is_refused_with_the_limit_and_a_bad_request_says_why() {
    let env = Env::new(Script::new()).await;
    let dir = todo_plugin(env.root());
    let _daemon = env.serve().await;
    let (mut owner, id) = Holder::open_with(
        &env,
        None,
        json!({ "plugin_dirs": [dir.to_string_lossy()] }),
    )
    .await;
    let session = json!(id);
    // Gate on the start payload before asking for the refused one, so a
    // slow start hook cannot land its payload in the refusal's read.
    until_start_payload(&env, &mut owner).await;

    owner.send(request(&session, 1, "huge", Value::Null)).await;
    let (reply, _) = reply_of(&mut owner).await;
    let error = reply["error"].as_str().expect("an error").to_string();
    assert!(error.contains("rb.emit"), "{error}");
    assert!(error.contains("over the limit of 65536"), "{error}");
    assert!(
        payloads(&owner.drain(QUIET).await).is_empty(),
        "a refused payload is sent to no one"
    );

    owner.send(request(&session, 2, "nope", Value::Null)).await;
    let reply = owner.until("PluginReply").await;
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["error"], "todo has no rpc method \"nope\"");

    owner
        .send(request(&Value::Null, 3, "add", json!({ "text": "x" })))
        .await;
    let reply = owner.until("PluginReply").await;
    assert!(
        reply["error"].as_str().unwrap().contains("needs a session"),
        "{reply}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observer_may_read_the_payloads_but_not_ask() {
    let env = Env::new(Script::new()).await;
    let dir = todo_plugin(env.root());
    let _daemon = env.serve().await;
    let (mut owner, id) = Holder::open_with(
        &env,
        None,
        json!({ "plugin_dirs": [dir.to_string_lossy()] }),
    )
    .await;
    let session = json!(id);
    until_start_payload(&env, &mut owner).await;

    let mut observer = Holder::connect(&env).await;
    observer
        .send(json!({ "AttachSession": { "session_id": id } }))
        .await;
    observer.until("AttachAccepted").await;
    observer
        .send(request(&session, 5, "add", json!({ "text": "sneaky" })))
        .await;
    let reply = observer.until("PluginReply").await;
    assert!(
        reply["error"].as_str().unwrap().contains("read-only"),
        "{reply}"
    );

    // The owner's request still works, and the list holds the owner's item.
    owner
        .send(request(&session, 6, "add", json!({ "text": "mine" })))
        .await;
    let reply = owner.until("PluginReply").await;
    assert_eq!(reply["result"]["count"], 2);
}

/// A headless run has no UI half to give a payload to: its stream carries
/// the session's events and none of the plugin's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_run_leaves_the_payloads_out_of_its_stream() {
    let env = Env::new(Script::new().text("hello")).await;
    let dir = todo_plugin(env.root());
    let dir = dir.to_string_lossy().into_owned();
    let out = env
        .rb(&[
            "--plugin-dir",
            &dir,
            "run",
            "--output-format",
            "stream-json",
            "say hello",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let types: Vec<String> = out
        .lines()
        .iter()
        .map(|event| event["type"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(types.contains(&"result".to_string()), "{types:?}");
    assert!(!types.contains(&"plugin".to_string()), "{types:?}");
}
