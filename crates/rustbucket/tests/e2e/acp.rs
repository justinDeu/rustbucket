//! Both sides of the ACP stdio transport, through the actual daemon.

use crate::harness::{CHILD_LIMIT, Env, Reply, Script, collect, signal};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout};

struct Editor {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Editor {
    async fn start(env: &Env) -> Self {
        Self::with_args(env, &["acp"]).await
    }

    async fn with_args(env: &Env, args: &[&str]) -> Self {
        let mut child = env.command(args).stdin(Stdio::piped()).spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut editor = Self { child, lines };
        editor.send(json!({"id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
        let welcome = editor.next().await;
        assert_eq!(welcome["result"]["protocolVersion"], 1, "{welcome}");
        assert!(welcome["result"]["agentCapabilities"]["sessionCapabilities"]["close"].is_object());
        editor
    }

    async fn send(&mut self, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(CHILD_LIMIT, self.lines.next_line())
            .await
            .expect("ACP response")
            .unwrap()
            .expect("agent connection");
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["jsonrpc"], "2.0", "{value}");
        value
    }

    async fn new_session(&mut self, path: &Path) -> Value {
        self.send(
            json!({"id":"session","method":"session/new","params":{"cwd":path,"mcpServers":[]}}),
        )
        .await;
        let msg = self.next().await;
        assert!(msg["result"]["sessionId"].is_string(), "{msg}");
        msg["result"]["sessionId"].clone()
    }

    async fn prompt(&mut self, sid: &Value, id: u32) {
        self.send(json!({"id":id,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"start"}]}})).await;
    }

    async fn permission(&mut self, sid: &Value) -> Value {
        let mut id = Value::Null;
        loop {
            let msg = self.next().await;
            assert_eq!(&msg["params"]["sessionId"], sid, "{msg}");
            if msg["method"] == "session/request_permission" {
                assert_eq!(id, "call_1");
                assert_eq!(msg["params"]["toolCall"]["toolCallId"], id);
                assert_eq!(
                    msg["params"]["toolCall"]["rawInput"]["command"],
                    "touch ran.marker"
                );
                return msg["id"].clone();
            }
            let update = &msg["params"]["update"];
            if update["sessionUpdate"] == "tool_call" {
                id = update["toolCallId"].clone();
            }
        }
    }

    async fn finish(self) {
        let output = collect(self.child).await;
        assert_eq!(output.code, Some(0), "{}", output.stderr);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stdio_mcp_server_must_match_the_trusted_plugin_and_stays_in_its_session() {
    let env = Env::new(Script::new().text("first").text("second")).await;
    env.write_file(".git/HEAD", "ref: refs/heads/main\n");
    let marker = env.work_dir.join("project-ran");
    env.write_file(
        ".rustbucket/init.lua",
        &format!("io.open({marker:?}, 'w'):close()"),
    );
    let root = env.root().join("test-mcp");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("plugin.json"),
        r#"{"name":"test-mcp","default_enabled":true}"#,
    )
    .unwrap();
    let mut server = crate::mcp_client::test_server();
    std::fs::write(
        root.join("mcp.json"),
        json!({"mcpServers":{"fs":server}}).to_string(),
    )
    .unwrap();
    server["env"] = json!([]);
    server["name"] = json!("fs");
    let mut editor =
        Editor::with_args(&env, &["acp", "--mcp-plugin", root.to_str().unwrap()]).await;
    let mut altered = server.clone();
    altered["env"] = json!([{"name":"EXTRA","value":"secret"}]);
    editor.send(json!({"id":1,"method":"session/new","params":{"cwd":env.work_dir,"mcpServers":[altered]}})).await;
    let rejected = editor.next().await;
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    assert!(!rejected.to_string().contains("secret"));
    editor.send(json!({"id":2,"method":"session/new","params":{"cwd":env.work_dir,"mcpServers":[server]}})).await;
    let session = editor.next().await;
    assert!(session["result"]["sessionId"].is_string(), "{session}");
    let other = editor.new_session(&env.work_dir).await;
    for (id, sid) in [(3, &session["result"]["sessionId"]), (4, &other)] {
        editor.prompt(sid, id).await;
        loop {
            let msg = editor.next().await;
            if msg["id"] == id {
                assert_eq!(msg["result"]["stopReason"], "end_turn", "{msg}");
                break;
            }
            assert_eq!(msg["method"], "session/update");
        }
    }
    let requests = env.server.requests();
    let has_echo = |request: &Value| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "mcp__fs__echo")
    };
    assert!(has_echo(&requests[0]));
    assert!(!has_echo(&requests[1]));
    assert!(
        !marker.exists(),
        "an explicit plugin never grants project trust"
    );
    editor.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identical_calls_in_different_sessions_never_share_an_approval() {
    let cmd = json!({"command":"touch ran.marker"});
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", cmd.clone())
            .tool("call_1", "shell", cmd)
            .text("done"),
    )
    .await;
    let second = env.work_dir.join("other");
    std::fs::create_dir(&second).unwrap();
    let mut editor = Editor::start(&env).await;
    let a = editor.new_session(&env.work_dir).await;
    let b = editor.new_session(&second).await;
    assert_ne!(a, b);
    editor.prompt(&a, 11).await;
    let first = editor.permission(&a).await;
    editor.prompt(&b, 12).await;
    let next = editor.permission(&b).await;
    assert_ne!(first, next);
    editor
        .send(json!({"method":"session/cancel","params":{"sessionId":a}}))
        .await;
    // A late answer to the cancelled request cannot approve another call.
    editor
        .send(json!({"id":first,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}))
        .await;
    loop {
        let msg = editor.next().await;
        if msg["id"] == 11 {
            assert_eq!(msg["result"]["stopReason"], "cancelled", "{msg}");
            break;
        }
        assert_eq!(msg["params"]["sessionId"], a, "{msg}");
    }
    assert!(!second.join("ran.marker").exists());
    editor
        .send(json!({"id":next,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}))
        .await;
    let mut answer = String::new();
    let mut completed = false;
    loop {
        let msg = editor.next().await;
        if msg["id"] == 12 {
            assert_eq!(msg["result"]["stopReason"], "end_turn", "{msg}");
            break;
        }
        assert_eq!(msg["params"]["sessionId"], b, "{msg}");
        let update = &msg["params"]["update"];
        if update["sessionUpdate"] == "agent_message_chunk" {
            answer.push_str(update["content"]["text"].as_str().unwrap());
        }
        completed |=
            update["sessionUpdate"] == "tool_call_update" && update["status"] == "completed";
    }
    assert!(completed);
    assert_eq!(answer, "done");
    assert!(second.join("ran.marker").is_file());
    assert!(!env.work_dir.join("ran.marker").exists());
    editor.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_disconnect_cancels_the_daemon_turn_and_closes_its_session() {
    let env = Env::new(Script::new().reply(Reply::Hang)).await;
    let marks = env.work_dir.join("marks");
    env.append_init_lua(&format!(
        r#"
        rb.on("turn.finished", function(ctx)
          rb.fs.write({marks:?} .. "/finished-" .. ctx.session_id,ctx.stop_reason,{{mkdir=true}})
        end)
        rb.on("session.closed", function(ctx)
          rb.fs.write({marks:?} .. "/closed-" .. ctx.session_id,"closed",{{mkdir=true}})
        end)
    "#
    ));
    let mut editor = Editor::start(&env).await;
    let sid = editor.new_session(&env.work_dir).await;
    editor.prompt(&sid, 1).await;
    env.server.wait_for_requests(1).await;
    editor.finish().await;
    let id = sid.as_str().unwrap();
    let finished = marks.join(format!("finished-{id}"));
    rb_engine_testing::wait_for_file(&marks.join(format!("closed-{id}"))).await;
    rb_engine_testing::wait_for_file(&finished).await;
    assert_eq!(std::fs::read_to_string(finished).unwrap(), "cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_inference_releases_the_session_for_its_next_prompt() {
    let env = Env::new(Script::new().reply(Reply::Hang).text("new answer")).await;
    let mut editor = Editor::start(&env).await;
    let sid = editor.new_session(&env.work_dir).await;
    editor.prompt(&sid, 5).await;
    env.server.wait_for_requests(1).await;
    editor
        .send(json!({"method":"session/cancel","params":{"sessionId":sid}}))
        .await;
    let cancelled = editor.next().await;
    assert_eq!(cancelled["id"], 5);
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );
    editor.prompt(&sid, 6).await;
    loop {
        let msg = editor.next().await;
        if msg["id"] == 6 {
            assert_eq!(msg["result"]["stopReason"], "end_turn", "{msg}");
            break;
        }
        assert_eq!(msg["method"], "session/update");
    }
    for id in [7, 8] {
        editor
            .send(json!({"method":"session/close","id":id,"params":{"sessionId":sid}}))
            .await;
        assert_eq!(editor.next().await["result"], json!({}));
    }
    editor.prompt(&sid, 9).await;
    assert_eq!(editor.next().await["error"]["code"], -32002);
    editor.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_notifies_the_agent_and_reaps_it_even_if_it_ignores_eof() {
    // A tiny wire peer. Its echoed update is a barrier proving our prompt
    // arrived. A FIFO keeps the child alive until the supervisor stops it.
    let agent = r#"
        set -eu
        mkfifo blocked
        read -r initialize
        echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
        read -r new
        echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"one"}}'
        read -r prompt
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"one","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ready"}}}}'
        read -r cancel
        printf '%s' "$cancel" > cancelled.json
        read -r never < blocked
    "#;
    let env = Env::new(Script::new()).await;
    let mut child = env
        .command(&["acp", "client", "--", "/bin/sh", "-c", agent])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hold")
        .await
        .unwrap();
    let mut buf = [0; 5];
    let mut stdout = child.stdout.take().unwrap();
    tokio::time::timeout(
        CHILD_LIMIT,
        tokio::io::AsyncReadExt::read_exact(&mut stdout, &mut buf),
    )
    .await
    .expect("agent ready")
    .unwrap();
    assert_eq!(&buf, b"ready");
    signal(&child, libc::SIGINT);
    let result = collect(child).await;
    assert_ne!(result.code, Some(0));
    assert!(
        result.stderr.contains("ACP prompt cancelled"),
        "{}",
        result.stderr
    );
    let cancel: Value =
        serde_json::from_slice(&std::fs::read(env.work_dir.join("cancelled.json")).unwrap())
            .unwrap();
    assert_eq!(
        cancel,
        json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"one"}})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registered_acp_tool_is_subject_to_the_command_gate_and_pipes_only_the_prompt() {
    let text = "--do-not-parse-as-an-option\n$(touch hidden.marker)";
    let call = json!({"prompt":text});
    let env = Env::new(
        Script::new()
            .tool("blocked", "ask_agent", call.clone())
            .text("refused")
            .tool("permitted", "ask_agent", call)
            .text("from the external agent")
            .text("done"),
    )
    .await;
    let binary = env!("CARGO_BIN_EXE_rustbucket");
    env.append_init_lua(&format!(
        r#"
        require("rb.acp").register({{
            name = "ask_agent", description = "Ask my test agent",
            binary = "{binary}", agent = "{binary}", args = {{ "acp" }},
        }})
    "#
    ));
    let blocked = env.rb(&["run", "Ask the agent"]).await;
    assert_eq!(blocked.code, Some(0), "{}", blocked.stderr);
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]["messages"]
            .to_string()
            .to_lowercase()
            .contains("approv")
    );
    let mut editor = Editor::start(&env).await;
    let sid = editor.new_session(&env.work_dir).await;
    editor.prompt(&sid, 10).await;
    let mut answered = false;
    loop {
        let msg = editor.next().await;
        if msg["id"] == 10 {
            assert_eq!(msg["result"]["stopReason"], "end_turn", "{msg}");
            break;
        }
        if msg["method"] == "session/request_permission" {
            assert!(!answered);
            assert_eq!(msg["params"]["toolCall"]["title"], "ask_agent");
            assert_eq!(msg["params"]["toolCall"]["rawInput"]["prompt"], text);
            answered = true;
            editor.send(json!({"id":msg["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow"}}})).await;
        }
    }
    assert!(answered);
    editor.finish().await;
    let requests = env.server.requests();
    assert_eq!(requests.len(), 5, "{}", requests[3]["messages"]);
    assert!(
        requests[3]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "user" && m["content"] == text)
    );
    assert!(
        requests[4]["messages"]
            .to_string()
            .contains("from the external agent")
    );
    assert!(!env.work_dir.join("hidden.marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_outbound_client_streams_text_and_denies_permissions_without_an_interactive_user() {
    let env = Env::new(Script::new().text("a streamed answer").tool(
        "shell_1",
        "shell",
        json!({"command":"touch denied.marker"}),
    ))
    .await;
    async fn call(env: &Env) -> crate::harness::Output {
        let args = [
            "acp",
            "client",
            "--",
            env!("CARGO_BIN_EXE_rustbucket"),
            "acp",
        ];
        let mut child = env.command(&args).stdin(Stdio::piped()).spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"test the adapter")
            .await
            .unwrap();
        collect(child).await
    }
    let ok = call(&env).await;
    assert_eq!(ok.code, Some(0), "{}", ok.stderr);
    assert_eq!(ok.stdout, "a streamed answer\n");
    let denied = call(&env).await;
    assert_ne!(denied.code, Some(0));
    assert!(
        denied.stderr.contains("Denied ACP permission request"),
        "{}",
        denied.stderr
    );
    assert!(!env.work_dir.join("denied.marker").exists());
}
