//! Daemon commands through the real binary: `ListCommands` and `RunCommand`
//! as a headless client drives them. `/compact`, a prompt an MCP server
//! offers, a plugin's command file, a Lua command, and a plugin's agent file
//! the model spawns.

use crate::harness::{Env, Holder, Reply, Script};
use crate::mcp_client::configure_user_server;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).expect("create dir");
    std::fs::write(path, text).expect("write file");
}

/// A plugin of the user's, on by default.
fn plugin(env: &Env, name: &str, files: &[(&str, &str)]) {
    let dir = env.config_dir.join("plugins").join(name);
    write(
        &dir,
        "plugin.json",
        &json!({ "name": name, "version": "1.0.0", "default_enabled": true }).to_string(),
    );
    for (rel, text) in files {
        write(&dir, rel, text);
    }
}

fn command<'a>(roster: &'a Value, name: &str) -> &'a Value {
    roster["commands"]
        .as_array()
        .and_then(|commands| commands.iter().find(|c| c["name"] == name))
        .unwrap_or_else(|| panic!("no command {name} in {roster}"))
}

async fn run_command(holder: &mut Holder, id: &str, name: &str, args: &str) {
    holder
        .send(json!({"RunCommand": {
            "session_id": id, "name": name, "args": args, "origin": "headless",
        }}))
        .await;
}

/// The events up to `TurnReady`, which a command that starts a turn ends
/// with. An `Error` before it is returned too.
async fn through_the_turn(holder: &mut Holder) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    loop {
        let (name, body) = holder
            .next(crate::harness::CHILD_LIMIT)
            .await
            .expect("the turn ends");
        let done = name == "TurnReady" || name == "Error";
        events.push((name, body));
        if done {
            return events;
        }
    }
}

fn names(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(name, _)| name.as_str()).collect()
}

/// The user message of a command's turn: the block that stands for
/// `/name args`.
fn invocation<'a>(events: &'a [(String, Value)], name: &str) -> &'a Value {
    events
        .iter()
        .filter(|(event, _)| event == "MessageAdded")
        .flat_map(|(_, body)| body["message"]["content"].as_array().into_iter().flatten())
        .find(|block| block["type"] == "skill_invocation" && block["name"] == name)
        .unwrap_or_else(|| panic!("no invocation of {name} in {events:?}"))
}

fn is_summary_request(body: &Value) -> bool {
    body.to_string()
        .contains("handoff summary of a coding session")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_client_runs_compact_through_run_command() {
    let env = Env::new(Script::with(|_, body| {
        if is_summary_request(body) {
            Reply::Text("## Goal\n- the summary\n".into())
        } else {
            Reply::Text("noted".into())
        }
    }))
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let roster = holder.until("CommandList").await;
    let compact = command(&roster, "compact");
    // The runtime's prompt component registers it.
    assert_eq!(compact["kind"], "builtin");
    assert_eq!(compact["owner"], "plugin:prompt");

    for text in ["first message", "second message", "third message"] {
        holder
            .send(json!({"SendMessage": {"session_id": id, "content": text}}))
            .await;
        through_the_turn(&mut holder).await;
    }
    let before = env.server.request_count();

    run_command(&mut holder, &id, "compact", "keep the API notes").await;
    let events = through_the_turn(&mut holder).await;
    let seen = names(&events);
    assert!(seen.contains(&"CompactionStarted"), "{seen:?}");
    let finished = events
        .iter()
        .find(|(name, _)| name == "CompactionFinished")
        .expect("the compaction finished");
    assert_eq!(finished.1["trigger"], "manual");
    assert_eq!(env.server.request_count(), before + 1);
    let request = &env.server.requests()[before];
    assert!(is_summary_request(request));
    assert!(
        request.to_string().contains("keep the API notes"),
        "the words after the command steer the summary"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_command_and_a_read_only_client_are_refused() {
    let env = Env::new(Script::new().text("ok")).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    run_command(&mut holder, &id, "no-such-command", "").await;
    let error = holder.until("Error").await;
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("unknown command: no-such-command"),
        "{error}"
    );

    // A client that does not own the session's input may not run commands.
    let mut other = Holder::connect(&env).await;
    other
        .send(json!({"AttachSession": {"session_id": id}}))
        .await;
    other.until("AttachAccepted").await;
    run_command(&mut other, &id, "compact", "").await;
    let refused = other.until("Error").await;
    assert!(
        refused["message"].as_str().unwrap().contains("read-only"),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mcp_prompt_is_a_command_that_fills_its_arguments_and_runs() {
    let env = Env::new(Script::new().text("hello, Ada")).await;
    configure_user_server(&env);
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    // The server connects after the session opened: ask until its prompt is
    // listed.
    let deadline = Instant::now() + Duration::from_secs(30);
    let roster = loop {
        holder
            .send(json!({"ListCommands": {"session_id": id}}))
            .await;
        let roster = holder.until("CommandList").await;
        if roster["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "fs:greet")
        {
            break roster;
        }
        assert!(Instant::now() < deadline, "the prompt never came: {roster}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let greet = command(&roster, "fs:greet");
    assert_eq!(greet["kind"], "mcp");
    assert_eq!(greet["owner"], "mcp:fs");
    assert_eq!(greet["description"], "Greet someone");
    assert_eq!(greet["args"][0]["name"], "who");
    assert_eq!(greet["args"][0]["required"], true);

    // A missing required argument is refused before a turn starts.
    run_command(&mut holder, &id, "fs:greet", "").await;
    let refused = holder.until("Error").await;
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("missing who: usage /fs:greet <who> [tone]"),
        "{refused}"
    );

    run_command(&mut holder, &id, "fs:greet", "Ada tone=warm").await;
    let events = through_the_turn(&mut holder).await;
    let block = invocation(&events, "fs:greet");
    assert_eq!(block["args"], "Ada tone=warm");
    assert_eq!(block["prompt"], "Greet Ada in a warm tone.");
    let request = env.server.requests().pop().expect("the model was asked");
    assert!(
        request.to_string().contains("Greet Ada in a warm tone."),
        "{request}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_command_file_expands_its_arguments_for_the_model() {
    let env = Env::new(Script::new().text("hello back")).await;
    plugin(
        &env,
        "kit",
        &[(
            "commands/hello.md",
            "---\ndescription: Greet someone\n---\nSay hello to $ARGUMENTS and mention $1.\n",
        )],
    );
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let roster = holder.until("CommandList").await;
    let hello = command(&roster, "kit:hello");
    assert_eq!(hello["short"], "hello");
    assert_eq!(hello["description"], "Greet someone");

    run_command(&mut holder, &id, "hello", "Ada Lovelace").await;
    let events = through_the_turn(&mut holder).await;
    let block = invocation(&events, "kit:hello");
    assert_eq!(
        block["prompt"].as_str().unwrap().trim_end(),
        "Say hello to Ada Lovelace and mention Ada."
    );
    let request = env.server.requests().pop().expect("the model was asked");
    assert!(
        request
            .to_string()
            .contains("Say hello to Ada Lovelace and mention Ada."),
        "{request}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_command_speaks_to_the_user_and_submits_a_turn() {
    let env = Env::new(Script::new().text("planned")).await;
    env.append_init_lua(
        r#"rb.commands.register("plan", {
  description = "Plan something",
  args = { { name = "what", required = true } },
  run = function(ctx)
    ctx.reply("planning " .. ctx.raw .. " for a " .. ctx.origin)
    ctx.submit("Please plan: " .. ctx.raw)
  end,
})"#,
    );
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let roster = holder.until("CommandList").await;
    assert_eq!(command(&roster, "plan")["owner"], "user");

    run_command(&mut holder, &id, "plan", "the release").await;
    let events = through_the_turn(&mut holder).await;
    let reply = events
        .iter()
        .find(|(name, _)| name == "CommandReply")
        .expect("the command spoke");
    assert_eq!(reply.1["text"], "planning the release for a headless");
    assert_eq!(reply.1["command"], "plan");
    let request = env.server.requests().pop().expect("the model was asked");
    let seen = request.to_string();
    assert!(seen.contains("Please plan: the release"), "{seen}");
    assert!(
        !seen.contains("planning the release"),
        "what a command says to the user never reaches the model"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_agent_file_is_an_agent_the_model_can_spawn() {
    let env = Env::new(Script::with(|_, body| {
        let text = body.to_string();
        if text.contains("[agent kit:scout]") {
            Reply::Text("scouted the code".into())
        } else if body["messages"]
            .as_array()
            .is_some_and(|messages| messages.iter().any(|m| m["role"] == "tool"))
        {
            Reply::Text("the scout is done".into())
        } else {
            Reply::Tools(vec![(
                "call_spawn".into(),
                "spawn".into(),
                json!({ "agent": "kit:scout", "background": false, "task": "look around" }),
            )])
        }
    }))
    .await;
    plugin(
        &env,
        "kit",
        &[(
            "agents/scout.md",
            "---\ndescription: Reads code\ntools: read_file, grep\n---\n[agent kit:scout]\n",
        )],
    );
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "send the scout"}}))
        .await;
    let events = through_the_turn(&mut holder).await;
    let spawned = events
        .iter()
        .find(|(name, _)| name == "ChildSpawned")
        .expect("a child was spawned");
    assert_eq!(spawned.1["agent"], "kit:scout");
    let finished = events
        .iter()
        .find(|(name, _)| name == "ChildFinished")
        .expect("the child finished");
    assert_eq!(finished.1["is_error"], false, "{finished:?}");

    holder.send(json!({"ListAgents": {"session_id": id}})).await;
    let agents = holder.until("AgentList").await;
    assert!(
        agents["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["name"] == "kit:scout"),
        "{agents}"
    );
}

/// `rustbucket run "/..."` is a command of the daemon, as it is in the TUI: the
/// headless client the user runs, not only a raw protocol client.
mod rb_run {
    use super::*;
    use crate::harness::{CHILD_LIMIT, signal};

    /// A command that waits for the cancel and keeps saying so, because a
    /// watcher may attach after its first reply.
    const WAIT_COMMAND: &str = r#"rb.commands.register("wait", {
  description = "Waits for the cancel",
  run = function(ctx)
    while not ctx.cancelled() do
      ctx.reply("waiting")
      rb.async.sleep(50)
    end
  end,
})"#;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compact_runs_as_a_command_and_not_as_text_for_the_model() {
        let env = Env::new(Script::with(|_, body| {
            if is_summary_request(body) {
                Reply::Text("## Goal\n- the summary\n".into())
            } else {
                Reply::Text("noted".into())
            }
        }))
        .await;
        let _daemon = env.serve().await;
        let first = env.rb(&["run", "first message"]).await;
        assert_eq!(first.code, Some(0), "{}", first.stderr);
        for text in ["second message", "third message"] {
            let out = env.rb(&["run", "--continue", text]).await;
            assert_eq!(out.code, Some(0), "{}", out.stderr);
        }
        let before = env.server.request_count();

        let out = env
            .rb(&["run", "--continue", "/compact keep the API notes"])
            .await;

        assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
        let requests = env.server.requests();
        assert_eq!(requests.len(), before + 1, "one request: the summary");
        assert!(is_summary_request(&requests[before]));
        assert!(
            requests[before].to_string().contains("keep the API notes"),
            "the words after the command steer the summary"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_plugins_prompt_command_expands_and_the_model_answers() {
        let env = Env::new(Script::new().text("hello back")).await;
        plugin(
            &env,
            "kit",
            &[(
                "commands/hello.md",
                "---\ndescription: Greet someone\n---\nSay hello to $ARGUMENTS.\n",
            )],
        );

        let out = env.rb(&["run", "/kit:hello Ada Lovelace"]).await;

        assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
        assert_eq!(out.stdout, "hello back\n");
        let request = env.server.requests().pop().expect("the model was asked");
        let seen = request.to_string();
        assert!(seen.contains("Say hello to Ada Lovelace."), "{seen}");
        assert!(
            !seen.contains("/kit:hello"),
            "the model never sees the slash"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lua_command_that_starts_no_turn_prints_what_it_said_and_asks_no_model() {
        let env = Env::new(Script::new().text("unused")).await;
        env.append_init_lua(
            r#"rb.commands.register("where", {
  description = "Says where it runs",
  run = function(ctx)
    ctx.reply("origin " .. ctx.origin)
    ctx.reply("args " .. ctx.raw)
  end,
})"#,
        );

        let out = env.rb(&["run", "/where  one  two"]).await;

        assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
        assert_eq!(out.stdout, "origin headless\nargs one  two\n");
        assert_eq!(env.server.request_count(), 0);

        let out = env.rb(&["run", "--output-format", "json", "/where"]).await;
        assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
        let result = out.json();
        assert_eq!(result["subtype"], "success");
        assert_eq!(result["result"], "origin headless\nargs ");
        assert_eq!(env.server.request_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_a_command_said_before_its_turn_goes_to_stderr() {
        let env = Env::new(Script::new().text("planned")).await;
        env.append_init_lua(
            r#"rb.commands.register("plan", {
  description = "Plan something",
  run = function(ctx)
    ctx.reply("planning " .. ctx.raw)
    ctx.submit("Please plan: " .. ctx.raw)
  end,
})"#,
        );

        let out = env.rb(&["run", "/plan the release"]).await;

        assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
        assert_eq!(out.stdout, "planned\n", "stdout carries the answer alone");
        assert!(
            out.stderr.contains("planning the release"),
            "{}",
            out.stderr
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_command_fails_the_run_as_a_usage_error() {
        let env = Env::new(Script::new().text("unused")).await;

        let out = env.rb(&["run", "/no-such-command now"]).await;

        assert_eq!(out.code, Some(2), "stdout: {}", out.stdout);
        assert!(
            out.stderr.contains("unknown command: no-such-command"),
            "{}",
            out.stderr
        );
        assert_eq!(env.server.request_count(), 0, "it never reached a model");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_command_that_raises_fails_the_run() {
        let env = Env::new(Script::new().text("unused")).await;
        env.append_init_lua(
            r#"rb.commands.register("boom", {
  description = "Raises",
  run = function(ctx) error("it broke") end,
})"#,
        );

        let out = env.rb(&["run", "/boom"]).await;

        assert_eq!(out.code, Some(1), "stdout: {}", out.stdout);
        assert!(out.stderr.contains("it broke"), "{}", out.stderr);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupt_cancels_a_command_that_waits() {
        let env = Env::new(Script::new().text("unused")).await;
        env.append_init_lua(WAIT_COMMAND);
        let _daemon = env.serve().await;
        let id = "7d9a1f0e-3c52-4b1a-9a60-1f2e3d4c5b6a";
        let mut child = env.spawn(&["run", "--session-id", id, "/wait"]);

        let _watcher = watch_until_it_speaks(&env, id).await;

        signal(&child, libc::SIGINT);
        let status = tokio::time::timeout(CHILD_LIMIT, child.wait())
            .await
            .expect("the run ends")
            .expect("wait");
        assert_eq!(status.code(), Some(130));
        assert_eq!(env.server.request_count(), 0);
    }

    /// A watcher client attached to session `id` once the run holds it, and
    /// the first thing a waiting command said. The watcher waits for the
    /// run's hold: the first client to attach owns the session's input, and
    /// a watcher that got there first would make the run read-only.
    async fn watch_until_it_speaks(env: &Env, id: &str) -> Holder {
        let mut watcher = Holder::connect(env).await;
        let deadline = Instant::now() + CHILD_LIMIT;
        loop {
            watcher
                .send(json!({"GetSessionStatus": {"session_id": id}}))
                .await;
            let status = watcher.until("SessionStatus").await;
            if status["held"] == true {
                break;
            }
            assert!(Instant::now() < deadline, "the run never held {id}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        watcher
            .send(json!({"AttachSession": {"session_id": id}}))
            .await;
        let accepted = watcher.until("AttachAccepted").await;
        assert_eq!(accepted["is_input_owner"], false, "{accepted}");
        let said = watcher.until("CommandReply").await;
        assert_eq!(said["text"], "waiting");
        watcher
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupt_line_cancels_a_waiting_command_and_the_run_goes_on() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let env = Env::new(Script::new().text("answered")).await;
        env.append_init_lua(WAIT_COMMAND);
        let _daemon = env.serve().await;
        let id = "0b5f3a52-7c1e-4a43-9a58-5d6a4f3b9e11";
        let mut child = env
            .command(&[
                "run",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--session-id",
                id,
            ])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn rustbucket");
        let mut stdin = child.stdin.take().expect("stdin");
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        stdin
            .write_all(b"{\"type\":\"user_message\",\"text\":\"/wait\"}\n")
            .await
            .unwrap();
        let _watcher = watch_until_it_speaks(&env, id).await;

        stdin
            .write_all(b"{\"type\":\"interrupt\"}\n")
            .await
            .unwrap();
        stdin
            .write_all(b"{\"type\":\"user_message\",\"text\":\"hello\"}\n")
            .await
            .unwrap();
        stdin.write_all(b"{\"type\":\"shutdown\"}\n").await.unwrap();
        let mut results = Vec::new();
        while let Some(line) = tokio::time::timeout(CHILD_LIMIT, lines.next_line())
            .await
            .expect("the run keeps talking")
            .expect("read a line")
        {
            let line: Value = serde_json::from_str(&line).expect("a JSON line");
            if line["type"] == "result" {
                results.push(line);
            }
        }
        let status = tokio::time::timeout(CHILD_LIMIT, child.wait())
            .await
            .expect("the run ends")
            .expect("wait");

        assert_eq!(results.len(), 2, "{results:?}");
        assert_eq!(results[0]["subtype"], "cancelled", "{results:?}");
        assert_eq!(results[1]["subtype"], "success", "{results:#?}");
        assert_eq!(results[1]["result"], "answered");
        assert_eq!(status.code(), Some(0));
    }
}
